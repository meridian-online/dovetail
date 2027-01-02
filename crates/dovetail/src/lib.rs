//! dovetail — thin CLI over dovetail-core.
//!
//! The command line lives here as [`cli_main`], so the `dovetail` binary and a
//! host that runs dovetail in its own child process share one entry point.
//!
//! `dovetail survey <paths...>` discovers how to load each file: it detects the
//! format and row-level structure, reports which fallback-ladder rung it chose
//! and why, and prints the emitted standalone load. Under-confident
//! detections route to suggest-and-confirm rather than emit blind. A nested
//! or wrapped file is landed through DuckDB first, and the report prints the
//! landing's steps.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dovetail_core::emit::DuplicatePolicy;
use dovetail_core::nominations::Nominations;
use dovetail_core::survey::{survey_file, Outcome};
use dovetail_core::transform::{run_jaq, JAQ_CORE_VERSION};

#[cfg(feature = "finetype-guided")]
use dovetail_core::FinetypeGuidedDetector;
#[cfg(not(feature = "finetype-guided"))]
use dovetail_core::ShapeHeuristicDetector;

const HELP: &str = "\
dovetail — the modelling layer of meridian. Discovers how to load unfamiliar
data and how datasets relate, then compiles those decisions into runnable,
auditable artifacts. It never executes a pipeline itself.

USAGE:
    dovetail <command> [args]

COMMANDS:
    survey <paths...>             Detect each file's format and row structure,
                                  then emit a standalone .sql load and a
                                  datapackage.json descriptor.
    jaq <program> <file>          Run a jq program through embedded jaq,
                                  emitting NDJSON (true passthrough).
    relate <db> [--out <path>] [--no-unpick]
                                  Discover and verify foreign keys across a
                                  loaded DuckDB; auto-accept the provable ones
                                  and write foreignKeys into the descriptor.
    model --db <duckdb> --pass <sample|full> --out <file>
                                  Write an Ossie semantic model of a loaded
                                  DuckDB: its datasets, fields and joins.
    enrich <db> --lake <[alias=]path-or-url> [--lake ...]
                                  Read each lake's meta.descriptors and
                                  meta.fields and confirm reference-table
                                  enrichments by sampled semi-join.

OPTIONS:
    -h, --help                    Show this help.

Run `dovetail <command> --help` for command-specific usage.
";

/// Run the command line over the process arguments and return its exit code.
pub fn cli_main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("survey") => run_survey_cmd(args.collect()),
        Some("jaq") => run_jaq_cmd(args.collect()),
        Some("relate") => run_relate(args.collect()),
        Some("model") => run_model_cmd(args.collect()),
        Some("enrich") => run_enrich_cmd(args.collect()),
        Some("--help") | Some("-h") | Some("help") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("dovetail: unknown command {other:?}");
            eprintln!("run `dovetail --help` for usage.");
            ExitCode::from(2)
        }
        None => {
            eprint!("{HELP}");
            ExitCode::from(2)
        }
    }
}

/// True if the args request help for a subcommand.
fn wants_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

const SURVEY_HELP: &str = "\
dovetail survey <paths...> [--nominations <file>]

Discover how to load each file into DuckDB. Detects the format and row-level
structure, emits a standalone .sql load plus a datapackage.json descriptor, and
reports which fallback-ladder rung it chose and why. Under-confident detections
are surfaced for confirmation rather than emitted blind.

A JSON, NDJSON, GeoJSON, Parquet or XML file is landed through DuckDB first
(JSON, NDJSON and Parquet when nested or wrapped; GeoJSON and XML always).
For non-XML files, a bounded probe (at most 10,000 rows, nothing installed)
reads it, unwraps a .json envelope's list of objects into rows with the rest in
a header struct (a document holding two such lists lands as its one row, and
says why), re-reads an exploded struct with map_inference_threshold = 1 (which
applies to the whole file), reads a discriminated payload as JSON cast to
VARIANT, and reads a struct of like records under names that are data (one per
platform, say) as a map from name to JSON. Such a struct is the one thing read
past the 10,000 rows: that column is checked over the whole file first, and
lands as inferred if any value is not a map. For XML, dovetail picks the repeating row element (or the root element when no
element repeats, when two or more lists of records repeat, when the only
repeating elements are attribute-only tags beside other content, or when a
short repeating list sits inside a single record beneath outer metadata, naming
any ancestor attributes and sibling elements left outside a chosen repeating
element), downloads DuckDB's community webbed extension on first use (saying
so, recording its version and SHA-256, and warning if they change), and reads
every record as text first (inference_mode := 'sax', all_varchar := true) so a
late field is not lost; where webbed has no build (such as Intel Macs), XML
stays unread. The load itself infers over every row, so the table may hold columns
the descriptor does not list, or a column of another type; the .sql header says
so, and says when the probe had to skip rows it could not read.
The report prints one line per step, note and warning, and the emitted .sql
names dovetail's and DuckDB's versions, each step, each note and any mismatch
with the tested webbed version (while a first-use download notice and a change
since the last run appear in the report and on stderr so re-surveying emits
identical SQL). Flat non-XML files load as before; one the probe cannot read
gains one line saying so.

ARGS:
    <paths...>                One or more input files (csv, tsv, parquet, ndjson,
                              json, geojson, xml).

OPTIONS:
    --nominations <file>       A declaration file naming a column's type by file
                               stem, the same file finetype reads. A nominated
                               label is taken as given: it replaces whatever was
                               detected and carries its taxonomy bounds into the
                               field's constraints.
";

fn run_survey_cmd(args: Vec<String>) -> ExitCode {
    if wants_help(&args) {
        print!("{SURVEY_HELP}");
        return ExitCode::SUCCESS;
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut nominations_path: Option<PathBuf> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--nominations" {
            let Some(value) = args.next() else {
                eprintln!("dovetail survey: --nominations requires a file path");
                return ExitCode::from(2);
            };
            nominations_path = Some(PathBuf::from(value));
        } else {
            paths.push(PathBuf::from(arg));
        }
    }

    if paths.is_empty() {
        eprintln!(
            "usage: dovetail survey <paths...> [--nominations <file>]   (see: dovetail survey --help)"
        );
        return ExitCode::from(2);
    }

    let nominations = match nominations_path {
        Some(path) => match Nominations::load(&path) {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("dovetail survey: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    run_survey(&paths, nominations.as_ref())
}

/// `dovetail relate <duckdb-path>`: read a loaded DuckDB, unpick its nested
/// columns, discover and verify candidate foreign keys, report accepted +
/// to-review edges (rejected noise is suppressed), print the views of the
/// proposed tables and constraint DDL for the auto-accepted edges, then each
/// table's role, the folds, the combinations and the nested decisions.
const RELATE_HELP: &str = "\
dovetail relate <duckdb-path> [--out <datapackage.json>] [--no-unpick]

Discover how the tables in a loaded DuckDB relate. Reads the database (read-only
discovery), scores candidate foreign keys on naming, value overlap and parent
key-likeness, then VERIFIES each against the data. Verified high-confidence edges
auto-accept (no manual step); coincidences and broken references are rejected;
plausible-but-unprovable edges are surfaced for review. Prints ACCEPT/REVIEW
status and constraint DDL for the accepted edges, then what each table is for
(entity, event, reference, bridge, snapshot or unclear), the lookups that fold
into the one table using them, and the tables that combine into one dataset.

A table with nested columns (STRUCT, LIST, MAP, JSON or VARIANT) is unpicked
first: each nested column is extracted into a table of its own, neatened in
place or kept nested, and the tables it proposes are related and scored with
the rest. The report then lists each nested column's decision, and the printed
SQL makes each proposed table as a view over the file's own tables before the
constraints; a join of a proposed table is a comment, not a constraint. A table
of the file that unpicking rewrote, or replaced by an envelope's rows, is
printed as a commented query, since a view of that name would hide the
explorer's table. Only the views block is meant to run as it is: the
constraints are ALTER TABLE ... ADD FOREIGN KEY, which DuckDB does not accept.
If unpicking fails outright, the tables are related as they landed and a
warning says why.

ARGS:
    <duckdb-path>           A DuckDB database the explorer has already loaded.

OPTIONS:
    --out <path>            Also write a datapackage.json with the discovered
                           foreignKeys inside each resource's Table Schema. A
                           table unpicking made has no path into the file; it
                           carries the SQL that makes it in x-dovetailDerived.
    --no-unpick             Leave nested columns as they landed and relate the
                           file's tables as they are.

Warnings go to stderr, each line prefixed `dovetail relate: warning:`.
";

/// Names a failure for `dovetail relate`'s unpicking to plant (`stop`,
/// `stop-later` or `fail`), so a test of the binary can see how it reports
/// one. Read only by a debug build: a release build never looks at it.
pub const UNPICK_FAULT_ENV: &str = "DOVETAIL_UNPICK_FAULT";

/// The failure [`UNPICK_FAULT_ENV`] plants, in a debug build; a value that
/// names none is an error naming the ones it can.
#[cfg(debug_assertions)]
fn planted_fault() -> Result<Option<dovetail_core::unpick_run::Fault>, String> {
    use dovetail_core::unpick_run::Fault;
    match std::env::var(UNPICK_FAULT_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(name) => Fault::parse(&name).map(Some).ok_or_else(|| {
            format!("{UNPICK_FAULT_ENV} is {name:?}; it takes `stop`, `stop-later` or `fail`")
        }),
        Err(e) => Err(format!(
            "{UNPICK_FAULT_ENV}: {e}; it takes `stop`, `stop-later` or `fail`"
        )),
    }
}

/// A release build plants no failure, whatever the environment holds.
#[cfg(not(debug_assertions))]
fn planted_fault() -> Result<Option<dovetail_core::unpick_run::Fault>, String> {
    Ok(None)
}

const RELATE_USAGE: &str =
    "usage: dovetail relate <duckdb-path> [--out <datapackage.json>] [--no-unpick]";

fn run_relate(args: Vec<String>) -> ExitCode {
    use dovetail_core::finetype_ext::TypingRequest;
    use dovetail_core::relate::{constraint_ddl, EdgeStatus};
    use dovetail_core::roles::Attached;
    use dovetail_core::unpick_run::UnpickOptions;
    if wants_help(&args) {
        print!("{RELATE_HELP}");
        return ExitCode::SUCCESS;
    }
    // dovetail relate <duckdb-path> [--out <datapackage.json>] [--no-unpick]
    let (mut db, mut out, mut unpick) = (None, None, true);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out" => match iter.next() {
                Some(path) if out.is_none() => out = Some(path.as_str()),
                _ => {
                    eprintln!("{RELATE_USAGE}");
                    return ExitCode::from(2);
                }
            },
            "--no-unpick" => unpick = false,
            d if db.is_none() && !d.starts_with("--") => db = Some(d),
            _ => {
                eprintln!("{RELATE_USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(db) = db else {
        eprintln!("{RELATE_USAGE}");
        return ExitCode::from(2);
    };
    // One session and one typing: the descriptor and the roles read the same
    // column evidence. The descriptor and join summary are out before the
    // roles are scored, so a roles failure leaves them in place.
    let fault = match planted_fault() {
        Ok(fault) => fault,
        Err(why) => {
            eprintln!("dovetail relate: {why}");
            return ExitCode::from(2);
        }
    };
    let opts = UnpickOptions {
        fault,
        ..UnpickOptions::default()
    };
    let parts =
        match Attached::open_with(std::path::Path::new(db), TypingRequest::Best, unpick, &opts)
            .and_then(|a| a.parts().map(|p| (a, p)))
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("dovetail relate: {db}: {e}");
                return ExitCode::FAILURE;
            }
        };
    let (attached, parts) = parts;
    for w in attached.unpick.warnings() {
        eprintln!("dovetail relate: warning: {w}");
    }
    let run = &parts.relate;
    let edges = &run.edges;

    // Write/update the Data Package descriptor with the discovered foreignKeys.
    if let Some(out_path) = out {
        let json = run.descriptor.to_string();
        if let Err(e) = std::fs::write(out_path, json) {
            eprintln!("dovetail relate: writing {out_path}: {e}");
            return ExitCode::FAILURE;
        }
        eprintln!("dovetail relate: wrote descriptor → {out_path}");
    }

    let (mut accepted_n, mut review_n) = (0u32, 0u32);
    for e in edges {
        let mark = match e.status {
            EdgeStatus::Accepted => {
                accepted_n += 1;
                "ACCEPT"
            }
            EdgeStatus::Suggested => {
                review_n += 1;
                "REVIEW"
            }
            EdgeStatus::Rejected => continue,
        };
        println!(
            "{mark}  {} -> {}  ({})",
            e.child.qualified(),
            e.parent.qualified(),
            e.reason
        );
    }
    eprintln!("\ndovetail relate: {accepted_n} accepted, {review_n} to review");
    let derived = &attached.derived;
    if !derived.is_empty() {
        println!("\n{}", derived.views_sql().trim_end());
    }
    if accepted_n > 0 {
        let ddl = match derived.is_empty() {
            true => constraint_ddl(edges),
            false => derived.constraint_ddl(edges),
        };
        println!("\n{}", ddl.trim_end());
    }
    match attached.roles(parts) {
        Ok(model) => println!("\n{}", model.render_summary().trim_end()),
        Err(e) => {
            eprintln!("dovetail relate: {db}: scoring table roles: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

const JAQ_HELP: &str = "\
dovetail jaq <program> <file>

Run a jq program through embedded, vendored jaq, emitting NDJSON. True
passthrough: the program is run unchanged, so a reviewer reads exactly what ran.
The embedded engine is pinned, so discovery and execution use the same bytes.

ARGS:
    <program>      A jq program (e.g. '.results[]').
    <file>         A JSON input file (one or many top-level values).

OPTIONS:
    --version      Print the embedded jaq-core version.
    -h, --help     Show this help.
";

/// `dovetail jaq <program> <file>` — run a jq program through embedded jaq,
/// emitting NDJSON. `dovetail jaq --version` stamps the embedded jaq version.
fn run_jaq_cmd(args: Vec<String>) -> ExitCode {
    if wants_help(&args) {
        print!("{JAQ_HELP}");
        return ExitCode::SUCCESS;
    }
    if args.first().map(|s| s.as_str()) == Some("--version") {
        println!("dovetail jaq: embedded jaq-core {JAQ_CORE_VERSION}");
        return ExitCode::SUCCESS;
    }
    let [program, file] = match args.as_slice() {
        [p, f] => [p, f],
        _ => {
            eprintln!("usage: dovetail jaq <program> <file>   (or: dovetail jaq --version)");
            return ExitCode::from(2);
        }
    };
    let input = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("dovetail jaq: {file}: {e}");
            return ExitCode::FAILURE;
        }
    };
    match run_jaq(program, &input) {
        Ok(out) => {
            print!("{}", out.to_ndjson());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run_survey(paths: &[PathBuf], nominations: Option<&Nominations>) -> ExitCode {
    // The shipped CLI surveys with the finetype-guided detector: it types each
    // column with the neural classifier when `DOVETAIL_FINETYPE_MODEL_DIR` is
    // configured, and with finetype's deterministic value-only typing floor
    // otherwise — so emitted descriptors carry semantic field types either way.
    // A `--no-default-features` build drops the ML stack and surveys structure
    // only via the shape-heuristic detector.
    #[cfg(feature = "finetype-guided")]
    let detector = FinetypeGuidedDetector::from_env();
    #[cfg(not(feature = "finetype-guided"))]
    let detector = ShapeHeuristicDetector::new();
    let mut had_error = false;

    for path in paths {
        match survey_file(
            path,
            &detector,
            DuplicatePolicy::default(),
            None,
            nominations,
        ) {
            Ok(report) => {
                if let Some(landing) = &report.landing {
                    for warning in &landing.warnings {
                        eprintln!("dovetail survey: warning: {warning}");
                    }
                }
                print!("{}", report.render());
                if let Outcome::Emitted {
                    sql, descriptor, ..
                } = &report.outcome
                {
                    println!("{sql}");
                    // The Data Package descriptor the survey assembled: its Table
                    // Schema carries the finetype semantic types the guided typer
                    // assigned each column (survey's half of the model).
                    match serde_json::to_string_pretty(descriptor) {
                        Ok(json) => println!("\n-- datapackage.json\n{json}"),
                        Err(e) => eprintln!("dovetail survey: descriptor serialization: {e}"),
                    }
                }
            }
            Err(e) => {
                eprintln!("dovetail survey: {}: {e}", path.display());
                had_error = true;
            }
        }
    }

    if had_error {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

const MODEL_USAGE: &str = "usage: dovetail model --db <duckdb> --pass <sample|full> --out <file> [--packages <dir>] [--base <file>] [--verify <file>] [--name <name>] [--no-unpick]";

const MODEL_HELP: &str = "\
dovetail model --db <duckdb> --pass <sample|full> --out <file>
               [--packages <dir>] [--base <file>] [--verify <file>] [--name <name>]
               [--no-unpick]

Write an Ossie semantic model of the tables in a loaded DuckDB: its datasets and
their fields, the joins between them, what each table is for, and the evidence
behind each decision. The database is only read.

The sample pass discovers on a sample of each table and proposes the model. The
full pass checks that proposal against every row, rewriting only grades and
evidence; without a usable --verify it discovers afresh on the full data.

A table with nested columns (STRUCT, LIST, MAP, JSON or VARIANT) is unpicked
first: each nested column is extracted into a dataset of its own, neatened in
place or kept nested, and the model says which. A proposed dataset's source is
its query over the database's own tables. Extractions the --base model rejects
stay nested, and its explorer's extracted datasets are measured with the rest.

OPTIONS:
    --db <duckdb>           The DuckDB holding the tables.
    --pass <sample|full>    Which pass to run.
    --out <file>            Where to write the model. It is written whole or not
                            at all, and its directory is created if missing.
    --packages <dir>        A directory of data packages that name and type the
                            datasets. Without it every table of the database is
                            a dataset, typed by FineType when it is available.
    --base <file>           The explorer's model, whose decisions are carried
                            through. It is never written.
    --verify <file>         For the full pass, the sample pass's model to check.
    --name <name>           The model's name. Defaults to the database file's
                            name without its extension.
    --no-unpick             Leave nested columns as they landed and model the
                            database's tables as they are.

Warnings go to stderr, each line prefixed `dovetail model:`.
";

/// `dovetail model` — run one pass of the Ossie model and write it to `--out`.
fn run_model_cmd(args: Vec<String>) -> ExitCode {
    use dovetail_core::finetype_ext::TypingRequest;
    use dovetail_core::ossie::{run_model, write, ModelRequest, Verified};
    if wants_help(&args) {
        print!("{MODEL_HELP}");
        return ExitCode::SUCCESS;
    }
    let usage = |why: &str| {
        eprintln!("dovetail model: {why}");
        eprintln!("{MODEL_USAGE}");
        ExitCode::from(2)
    };

    let (mut db, mut pass, mut out) = (None, None, None);
    let (mut packages, mut base, mut verify, mut name) = (None, None, None, None);
    let mut unpick = true;
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
            "--no-unpick" => {
                unpick = false;
                continue;
            }
            "--db" => &mut db,
            "--pass" => &mut pass,
            "--out" => &mut out,
            "--packages" => &mut packages,
            "--base" => &mut base,
            "--verify" => &mut verify,
            "--name" => &mut name,
            other => return usage(&format!("unexpected argument {other:?}")),
        };
        let Some(value) = args.next() else {
            return usage(&format!("{flag} requires a value"));
        };
        *slot = Some(value);
    }
    let Some(db) = db.map(PathBuf::from) else {
        return usage("--db is required");
    };
    let Some(out) = out.map(PathBuf::from) else {
        return usage("--out is required");
    };
    let pass = match pass.as_deref() {
        Some("sample") => Verified::Sample,
        Some("full") => Verified::Full,
        Some(other) => return usage(&format!("--pass is sample or full, not {other:?}")),
        None => return usage("--pass is required"),
    };
    if verify.is_some() && pass == Verified::Sample {
        eprintln!("dovetail model: --verify applies to the full pass only; ignored");
        verify = None;
    }
    let mut writing = out.as_os_str().to_owned();
    writing.push(".writing");
    let writing = PathBuf::from(writing);
    for (flag, other) in [
        ("--db", Some(db.as_path())),
        ("--base", base.as_ref().map(Path::new)),
        ("--verify", verify.as_ref().map(Path::new)),
    ] {
        if let Some(other) = other {
            if same_path(&out, other) {
                return usage(&format!(
                    "--out is the same file as {flag}; name a different path"
                ));
            }
            if same_path(&writing, other) {
                return usage(&format!(
                    "{flag} is the file {} that --out is written through; name a different path",
                    writing.display()
                ));
            }
        }
    }
    let name = name.unwrap_or_else(|| {
        db.file_stem()
            .map_or_else(|| "model".to_owned(), |s| s.to_string_lossy().into_owned())
    });

    let req = ModelRequest {
        db,
        packages: packages.map(PathBuf::from),
        pass,
        base: base.map(PathBuf::from),
        verify: verify.map(PathBuf::from),
        name,
        typing: TypingRequest::Best,
        unpick,
    };
    let (model, warnings) = match run_model(&req) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("dovetail model: {e}");
            return ExitCode::FAILURE;
        }
    };
    for w in &warnings {
        eprintln!("dovetail model: {w}");
    }
    if let Err(e) = write_atomically(&out, &write(&model)) {
        eprintln!("dovetail model: writing {}: {e}", out.display());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

const ENRICH_USAGE: &str = "usage: dovetail enrich <duckdb-path> --lake <[alias=]path-or-url> [--lake ...] [--table <name>] [--column <name>] [--sample <n>] [--min-overlap <0..1>] [--json]";

const ENRICH_HELP: &str = "\
dovetail enrich <duckdb-path> --lake <[alias=]path-or-url> [--lake ...]
                [--table <name>] [--column <name>]
                [--sample <n>] [--min-overlap <0..1>] [--json]

Suggest reference tables from one or more DuckLake catalogues that enrich the
columns of a loaded DuckDB. Reads each lake's meta.descriptors and meta.fields
read-only, narrows candidate keys by FineType label and field constraints
before touching lake data, and confirms each candidate with a sampled semi-join.

ARGS:
    <duckdb-path>           A DuckDB database the explorer has already loaded.

OPTIONS:
    --lake <[alias=]src>    A lake catalogue file, http(s) URL, or
                            ducklake:<src> (repeatable). Prefix with `alias=`
                            to set the SQL catalog name.
    --table <name>          Check only this table of the database.
    --column <name>         Check only this column name.
    --sample <n>            Max distinct non-null values sampled per column
                            for the semi-join (default: 200).
    --min-overlap <0..1>    Minimum fraction of sampled distinct values that
                            must match a lake key (default: 0.5).
    --json                  Write the full result as JSON to stdout.
";

fn run_enrich_cmd(args: Vec<String>) -> ExitCode {
    use dovetail_core::enrich::{
        enrich_path, render_summary, EnrichOptions, EnrichStatus, LakeSpec,
    };
    use dovetail_core::finetype_ext::TypingRequest;

    if wants_help(&args) {
        print!("{ENRICH_HELP}");
        return ExitCode::SUCCESS;
    }
    let usage = |why: &str| {
        eprintln!("dovetail enrich: {why}");
        eprintln!("{ENRICH_USAGE}");
        ExitCode::from(2)
    };

    let mut db: Option<PathBuf> = None;
    let mut lakes: Vec<LakeSpec> = Vec::new();
    let mut options = EnrichOptions::default();
    let mut json_output = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--lake" => {
                let Some(val) = iter.next() else {
                    return usage("--lake requires a path or URL");
                };
                match LakeSpec::parse(&val) {
                    Ok(spec) => lakes.push(spec),
                    Err(e) => return usage(&e.to_string()),
                }
            }
            "--table" => {
                let Some(val) = iter.next() else {
                    return usage("--table requires a table name");
                };
                options.table = Some(val);
            }
            "--column" => {
                let Some(val) = iter.next() else {
                    return usage("--column requires a column name");
                };
                options.column = Some(val);
            }
            "--sample" => {
                let Some(val) = iter.next() else {
                    return usage("--sample requires a positive integer");
                };
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => options.sample_size = n,
                    _ => {
                        return usage(&format!("--sample must be a positive integer, got {val:?}"))
                    }
                }
            }
            "--min-overlap" => {
                let Some(val) = iter.next() else {
                    return usage("--min-overlap requires a number in (0, 1]");
                };
                match val.parse::<f64>() {
                    Ok(f) if f.is_finite() && f > 0.0 && f <= 1.0 => options.min_overlap = f,
                    _ => {
                        return usage(&format!(
                            "--min-overlap must be a number in (0, 1], got {val:?}"
                        ))
                    }
                }
            }
            "--json" => json_output = true,
            other if other.starts_with('-') => {
                return usage(&format!("unexpected option {other:?}"));
            }
            path => {
                if db.is_some() {
                    return usage(&format!("unexpected extra argument {path:?}"));
                }
                db = Some(PathBuf::from(path));
            }
        }
    }

    let Some(db) = db else {
        return usage("<duckdb-path> is required");
    };
    if lakes.is_empty() {
        return usage("at least one --lake is required");
    }

    let run = match enrich_path(&db, &lakes, &options, TypingRequest::Best) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("dovetail enrich: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json_output {
        match serde_json::to_string_pretty(&run) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("dovetail enrich: serialising JSON: {e}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }

    let summary = render_summary(&run);
    if !summary.is_empty() {
        print!("{summary}");
    }
    for warning in &run.warnings {
        eprintln!("dovetail enrich: warning: {warning}");
    }
    let confirmed = run
        .suggestions
        .iter()
        .filter(|s| s.status == EnrichStatus::Confirmed)
        .count();
    let suggested = run
        .suggestions
        .iter()
        .filter(|s| s.status == EnrichStatus::Suggested)
        .count();
    eprintln!(
        "dovetail enrich: {confirmed} confirmed, {suggested} suggested \
         (ran {} semi-join(s) over {} indexed lake key(s) across {} lake(s); {})",
        run.candidates_checked, run.key_columns_indexed, run.lakes_attached, run.typing
    );
    ExitCode::SUCCESS
}

/// Whether two paths name the same file. A path that exists is canonicalised; one that
/// does not has its longest existing ancestor canonicalised (so symlinks resolve as the
/// filesystem does) and the rest appended with `.` and `..` collapsed.
fn same_path(a: &Path, b: &Path) -> bool {
    use std::path::Component;
    let resolve = |p: &Path| {
        let full = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        let parts: Vec<Component> = full.components().collect();
        // The longest prefix of components that exists, as the filesystem resolves it.
        let (mut real, from) = (0..=parts.len())
            .rev()
            .find_map(|n| {
                let prefix: PathBuf = parts[..n].iter().collect();
                std::fs::canonicalize(&prefix).ok().map(|r| (r, n))
            })
            .unwrap_or_else(|| (full.clone(), parts.len()));
        // What does not exist yet: `.` and `..` collapse lexically there.
        let mut tail: Vec<&Component> = Vec::new();
        for c in &parts[from..] {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    if tail.pop().is_none() {
                        real.pop();
                    }
                }
                other => tail.push(other),
            }
        }
        real.extend(tail);
        real
    };
    resolve(a) == resolve(b)
}

/// Write `text` to `<out>.writing` beside `out`, then rename it over `out`, so a
/// reader sees the whole model or none. A failure removes the `.writing` file.
fn write_atomically(out: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(".writing");
    let tmp = PathBuf::from(tmp);
    let done = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, out));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}
