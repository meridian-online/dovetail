//! A DuckDB type string as a tree, and the nested places inside a column.
//!
//! DuckDB describes a column's type as text, such as
//! `STRUCT(sku VARCHAR, qty INTEGER)[]`. Unpicking needs to know which parts
//! are structs, lists, maps and the rest, so this module parses that text into
//! a [`NestedType`] and prints it back as SQL that parses to the same tree. It is pure: it reads no
//! database and runs no SQL.

use crate::relate::quote;

/// A DuckDB type, with the nested kinds told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedType {
    /// The type as DuckDB writes it, such as `VARCHAR`, `DECIMAL(18,3)`,
    /// `GEOMETRY('OGC:CRS84')` or `"NULL"`.
    Scalar(String),
    /// A struct; field names are stored unquoted.
    Struct(Vec<(String, NestedType)>),
    /// A variable-length list, `T[]`.
    List(Box<NestedType>),
    /// A fixed-length array, `T[n]`.
    Array(Box<NestedType>, usize),
    /// A map from key type to value type.
    Map(Box<NestedType>, Box<NestedType>),
    /// A union of named members.
    Union(Vec<(String, NestedType)>),
    /// The `JSON` type.
    Json,
    /// The `VARIANT` type.
    Variant,
}

/// How many type levels deep [`parse_type`] reads before it gives up, so a
/// hostile string cannot exhaust the stack.
pub const MAX_TYPE_DEPTH: usize = 64;

/// Parse a DuckDB type string, as `typeof` or `DESCRIBE` prints it.
pub fn parse_type(duckdb_type: &str) -> Result<NestedType, String> {
    let mut parser = Parser {
        text: duckdb_type.as_bytes(),
        source: duckdb_type,
        at: 0,
        depth: 0,
    };
    parser.skip_spaces();
    let ty = parser.parse_type()?;
    parser.skip_spaces();
    if parser.at != parser.text.len() {
        return Err(format!(
            "unexpected text {:?} after the type in {duckdb_type:?}",
            &duckdb_type[parser.at..]
        ));
    }
    Ok(ty)
}

impl NestedType {
    /// Whether the type is anything but a plain scalar.
    pub fn is_nested(&self) -> bool {
        !matches!(self, NestedType::Scalar(_))
    }

    /// Valid DuckDB SQL for the type, which [`parse_type`] reads back to the
    /// same tree. Every struct and union field name is double-quoted, so the
    /// text is not promised to equal DuckDB's own print byte for byte.
    pub fn to_sql(&self) -> String {
        match self {
            NestedType::Scalar(text) => text.clone(),
            NestedType::Struct(fields) => format!("STRUCT({})", fields_sql(fields)),
            NestedType::Union(members) => format!("UNION({})", fields_sql(members)),
            NestedType::List(inner) => format!("{}[]", inner.to_sql()),
            NestedType::Array(inner, n) => format!("{}[{n}]", inner.to_sql()),
            NestedType::Map(key, value) => format!("MAP({}, {})", key.to_sql(), value.to_sql()),
            NestedType::Json => "JSON".to_string(),
            NestedType::Variant => "VARIANT".to_string(),
        }
    }
}

fn fields_sql(fields: &[(String, NestedType)]) -> String {
    fields
        .iter()
        .map(|(name, ty)| format!("{} {}", quote(name), ty.to_sql()))
        .collect::<Vec<_>>()
        .join(", ")
}

struct Parser<'a> {
    text: &'a [u8],
    source: &'a str,
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn skip_spaces(&mut self) {
        while self.text.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!(
                "expected {:?} at offset {} in {:?}",
                byte as char, self.at, self.source
            ))
        }
    }

    /// A base type followed by any number of `[]` and `[n]` suffixes.
    fn parse_type(&mut self) -> Result<NestedType, String> {
        if self.depth >= MAX_TYPE_DEPTH {
            return Err(format!(
                "type nests deeper than {MAX_TYPE_DEPTH} levels in {:?}",
                self.source
            ));
        }
        self.depth += 1;
        let parsed = self.parse_suffixed();
        self.depth -= 1;
        parsed
    }

    fn parse_suffixed(&mut self) -> Result<NestedType, String> {
        let mut ty = self.parse_base()?;
        while self.peek() == Some(b'[') {
            self.at += 1;
            let start = self.at;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.at += 1;
            }
            let digits = &self.source[start..self.at];
            self.expect(b']')?;
            ty = if digits.is_empty() {
                NestedType::List(Box::new(ty))
            } else {
                let n = digits
                    .parse::<usize>()
                    .map_err(|e| format!("array length {digits:?}: {e}"))?;
                NestedType::Array(Box::new(ty), n)
            };
        }
        Ok(ty)
    }

    fn parse_base(&mut self) -> Result<NestedType, String> {
        let rest = &self.source[self.at..];
        if let Some(open) = keyword_call(rest, "STRUCT") {
            self.at += open;
            let fields = self.parse_fields()?;
            return Ok(NestedType::Struct(fields));
        }
        if let Some(open) = keyword_call(rest, "UNION") {
            self.at += open;
            let members = self.parse_fields()?;
            return Ok(NestedType::Union(members));
        }
        if let Some(open) = keyword_call(rest, "MAP") {
            self.at += open;
            let key = self.parse_type()?;
            self.skip_spaces();
            self.expect(b',')?;
            self.skip_spaces();
            let value = self.parse_type()?;
            self.skip_spaces();
            self.expect(b')')?;
            return Ok(NestedType::Map(Box::new(key), Box::new(value)));
        }
        let scalar = self.scan_scalar()?;
        Ok(match scalar.as_str() {
            "JSON" => NestedType::Json,
            "VARIANT" => NestedType::Variant,
            _ => NestedType::Scalar(scalar),
        })
    }

    /// After the opening parenthesis: `name type, name type)`.
    fn parse_fields(&mut self) -> Result<Vec<(String, NestedType)>, String> {
        let mut fields = Vec::new();
        loop {
            self.skip_spaces();
            let name = self.parse_name()?;
            self.skip_spaces();
            let ty = self.parse_type()?;
            fields.push((name, ty));
            self.skip_spaces();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b')') => {
                    self.at += 1;
                    return Ok(fields);
                }
                _ => {
                    return Err(format!(
                        "expected ',' or ')' at offset {} in {:?}",
                        self.at, self.source
                    ))
                }
            }
        }
    }

    /// A field name: a double-quoted identifier (a doubled quote is one quote)
    /// or a bare word.
    fn parse_name(&mut self) -> Result<String, String> {
        if self.peek() == Some(b'"') {
            let (name, end) = read_quoted(self.source, self.at)?;
            self.at = end;
            return Ok(name);
        }
        let start = self.at;
        while self
            .peek()
            .is_some_and(|b| !b.is_ascii_whitespace() && b != b',' && b != b')')
        {
            self.at += 1;
        }
        if self.at == start {
            return Err(format!(
                "expected a field name at offset {start} in {:?}",
                self.source
            ));
        }
        Ok(self.source[start..self.at].to_string())
    }

    /// A scalar runs to the next top-level `,` `)` or `[`, with parentheses and
    /// quotes inside it kept whole.
    fn scan_scalar(&mut self) -> Result<String, String> {
        let start = self.at;
        let mut depth = 0usize;
        while let Some(byte) = self.peek() {
            match byte {
                b'"' | b'\'' => {
                    self.at = skip_quoted(self.source, self.at, byte)?;
                    continue;
                }
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                b',' | b'[' if depth == 0 => break,
                _ => {}
            }
            self.at += 1;
        }
        if depth != 0 {
            return Err(format!("unbalanced parentheses in {:?}", self.source));
        }
        let scalar = self.source[start..self.at].trim_end();
        if scalar.is_empty() {
            return Err(format!(
                "expected a type at offset {start} in {:?}",
                self.source
            ));
        }
        Ok(scalar.to_string())
    }
}

/// When `rest` opens with `keyword(`, the length of that opening.
fn keyword_call(rest: &str, keyword: &str) -> Option<usize> {
    let after = rest.strip_prefix(keyword)?;
    after.starts_with('(').then_some(keyword.len() + 1)
}

/// Read a double-quoted identifier starting at `at`; returns it unquoted and
/// the offset after its closing quote.
fn read_quoted(source: &str, at: usize) -> Result<(String, usize), String> {
    let bytes = source.as_bytes();
    let mut name = String::new();
    let mut i = at + 1;
    let mut run = i;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                name.push_str(&source[run..=i]);
                i += 2;
                run = i;
                continue;
            }
            name.push_str(&source[run..i]);
            return Ok((name, i + 1));
        }
        i += 1;
    }
    Err(format!("unterminated quote in {source:?}"))
}

/// The offset after the quoted run that opens at `at` with `quote`; a doubled
/// quote inside stays part of the run.
fn skip_quoted(source: &str, at: usize, quote: u8) -> Result<usize, String> {
    let bytes = source.as_bytes();
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return Ok(i + 1);
        }
        i += 1;
    }
    Err(format!("unterminated quote in {source:?}"))
}

/// One nested place in a column: the column itself, and each nested member
/// reached through struct fields only (never through a list or map), to
/// `max_depth` struct levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedPath {
    pub path: Vec<String>,
    pub ty: NestedType,
}

/// The nested places in `column`, outermost first and struct fields in order.
/// A scalar column has none.
pub fn nested_paths(column: &str, ty: &NestedType, max_depth: usize) -> Vec<NestedPath> {
    nested_paths_within(column, ty, max_depth, usize::MAX)
}

/// As [`nested_paths`], but a struct of more than `max_fields` fields is listed
/// and not walked into.
pub fn nested_paths_within(
    column: &str,
    ty: &NestedType,
    max_depth: usize,
    max_fields: usize,
) -> Vec<NestedPath> {
    let mut out = Vec::new();
    let limits = (max_depth, max_fields);
    collect_paths(vec![column.to_string()], ty, 0, limits, &mut out);
    out
}

/// `(max_depth, max_fields)`.
type Limits = (usize, usize);

fn collect_paths(
    path: Vec<String>,
    ty: &NestedType,
    depth: usize,
    limits: Limits,
    out: &mut Vec<NestedPath>,
) {
    if !ty.is_nested() {
        return;
    }
    out.push(NestedPath {
        path: path.clone(),
        ty: ty.clone(),
    });
    if let NestedType::Struct(fields) = ty {
        let (max_depth, max_fields) = limits;
        if depth < max_depth && fields.len() <= max_fields {
            for (name, field) in fields {
                let mut next = path.clone();
                next.push(name.clone());
                collect_paths(next, field, depth + 1, limits, out);
            }
        }
    }
}

/// The path as a SQL expression, each part quoted: `"a"."b"."c"`.
pub fn path_sql(path: &[String]) -> String {
    path.iter()
        .map(|part| quote(part))
        .collect::<Vec<_>>()
        .join(".")
}

/// The path as the text `column_path` takes everywhere: `a.b.c`.
pub fn path_text(path: &[String]) -> String {
    path.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINTED: &[&str] = &[
        "STRUCT(sku VARCHAR, qty INTEGER)[]",
        "STRUCT(\"key\" VARCHAR, \"#text\" DECIMAL(18,3), \"a \"\"b\" JSON)",
        "MAP(VARCHAR, BIGINT[])",
        "DOUBLE[3]",
        "VARIANT",
        "GEOMETRY('OGC:CRS84')",
        "\"NULL\"",
    ];

    #[test]
    fn parses_what_duckdb_describes() {
        use NestedType::*;
        let s = |t: &str| Scalar(t.to_string());
        assert_eq!(
            parse_type("STRUCT(sku VARCHAR, qty INTEGER)[]").unwrap(),
            List(Box::new(Struct(vec![
                ("sku".into(), s("VARCHAR")),
                ("qty".into(), s("INTEGER"))
            ])))
        );
        assert_eq!(
            parse_type("STRUCT(\"key\" VARCHAR, \"#text\" DECIMAL(18,3), \"a \"\"b\" JSON)")
                .unwrap(),
            Struct(vec![
                ("key".into(), s("VARCHAR")),
                ("#text".into(), s("DECIMAL(18,3)")),
                ("a \"b".into(), Json)
            ])
        );
        assert_eq!(
            parse_type("MAP(VARCHAR, BIGINT[])").unwrap(),
            Map(
                Box::new(s("VARCHAR")),
                Box::new(List(Box::new(s("BIGINT"))))
            )
        );
        assert_eq!(
            parse_type("DOUBLE[3]").unwrap(),
            Array(Box::new(s("DOUBLE")), 3)
        );
        assert_eq!(parse_type("VARIANT").unwrap(), Variant);
        assert_eq!(
            parse_type("GEOMETRY('OGC:CRS84')").unwrap(),
            s("GEOMETRY('OGC:CRS84')")
        );
        assert_eq!(parse_type("\"NULL\"").unwrap(), s("\"NULL\""));
        assert!(parse_type("STRUCT(a VARCHAR").is_err());
    }

    #[test]
    fn round_trips() {
        for printed in PRINTED {
            let tree = parse_type(printed).unwrap();
            assert_eq!(parse_type(&tree.to_sql()).unwrap(), tree, "{printed}");
        }
    }

    #[test]
    fn malformed_types_are_errors() {
        for bad in [
            "",
            "STRUCT()",
            "VARCHAR)",
            "INT[]]",
            "STRUCT(\"a VARCHAR)",
            "MAP(VARCHAR)",
            "X[99999999999999999999]",
            "DECIMAL(1,2",
        ] {
            assert!(parse_type(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn nesting_beyond_the_depth_cap_is_an_error() {
        let nest = |levels: usize| {
            format!(
                "{}INTEGER{}",
                "STRUCT(a ".repeat(levels),
                ")".repeat(levels)
            )
        };
        assert!(parse_type(&nest(MAX_TYPE_DEPTH - 1)).is_ok());
        assert!(parse_type(&nest(MAX_TYPE_DEPTH + 1)).is_err());
        assert!(parse_type(&nest(100_000)).is_err());
    }

    #[test]
    fn paths_stop_at_lists_and_maps() {
        let ty = parse_type(
            "STRUCT(stable STRUCT(files STRUCT(a VARCHAR, b VARCHAR), rebuild INTEGER), tags VARCHAR[])",
        )
        .unwrap();
        let got: Vec<String> = nested_paths("bottle", &ty, 4)
            .iter()
            .map(|p| path_text(&p.path))
            .collect();
        assert_eq!(
            got,
            [
                "bottle",
                "bottle.stable",
                "bottle.stable.files",
                "bottle.tags"
            ]
        );
        assert_eq!(nested_paths("bottle", &ty, 1).len(), 3);
        assert_eq!(nested_paths_within("bottle", &ty, 4, 2).len(), 4);
        assert_eq!(nested_paths_within("bottle", &ty, 4, 1).len(), 1);
        assert_eq!(path_sql(&["a".into(), "#text".into()]), "\"a\".\"#text\"");
        let list = parse_type("STRUCT(a VARCHAR)[]").unwrap();
        assert_eq!(nested_paths("items", &list, 4).len(), 1);
        assert!(nested_paths("n", &parse_type("INTEGER").unwrap(), 4).is_empty());
    }

    #[test]
    fn parses_every_type_the_engine_prints() {
        let con = duckdb::Connection::open_in_memory().unwrap();
        let exprs = [
            "union_value(num := 1)",
            "[1.5::DOUBLE, 2.5, 3.5]::DOUBLE[3]",
            "MAP {'a': [{'k': 1, 'order': 'x', 'Mixed Case': 2, 'q\"uote': 3}]}",
            "TIMESTAMPTZ '2024-01-01 00:00:00+00'",
            "1.234::DECIMAL(18,3)",
            "{'a': {'b': [1, 2]}, 'c': MAP {'x': 1}}",
            "[[1, 2], [3]]",
            "'{}'::JSON",
            "{'name': 1, 'value': 2, 'type': 3, 'time': 4, 'position': 5, 'window': 6, 'only': 7}",
            "{'ABC': 1, 'café': 2, 'ünï': [{'x': 1}]}",
        ];
        for expr in exprs {
            let printed: String = con
                .query_row(&format!("SELECT typeof({expr})"), [], |row| row.get(0))
                .unwrap();
            let ty = parse_type(&printed).unwrap_or_else(|e| panic!("{printed}: {e}"));
            let sql = ty.to_sql();
            let again: String = con
                .query_row(&format!("SELECT typeof(CAST(NULL AS {sql}))"), [], |row| {
                    row.get(0)
                })
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(parse_type(&again).unwrap(), ty, "round trip of {expr}");
        }
    }
}
