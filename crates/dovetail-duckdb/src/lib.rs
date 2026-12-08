//! dovetail's DuckDB extension: `LOAD dovetail`, then table functions that
//! return what `dovetail relate` measures and decides about a DuckDB
//! database's tables.
//!
//! ```sql
//! LOAD 'dovetail.duckdb_extension';
//! SELECT table_name, role, score FROM dovetail_roles('shop.duckdb');
//! SELECT * FROM dovetail_relate('shop.duckdb') WHERE status = 'accepted';
//! ```
//!
//! Each function takes one argument, the path of a DuckDB file, as the CLI
//! does. The run attaches that file read-only to a private in-memory DuckDB and
//! types its columns through FineType's extension when
//! `DOVETAIL_FINETYPE_EXTENSION` and `FINETYPE_MODEL_DIR` name the pinned
//! release, else by the model-free floor. It does not take an attached
//! database's name: a table function has no connection to the database that
//! called it, and the database handle DuckDB gives an extension is valid only
//! while the extension loads.
//!
//! What each function returns is decided in `dovetail_core::sql_tables`; this
//! crate only copies those rows into DuckDB's vectors.

use std::error::Error;
use std::ffi::CString;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use dovetail_core::enrich::LakeSpec;
use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::sql_tables::{enrich_table_for_path, Analysis, Cell, SqlTable, SqlType};
use duckdb::core::{DataChunkHandle, Inserter, LogicalTypeHandle, LogicalTypeId};
use duckdb::ffi;
use duckdb::vtab::{BindInfo, InitInfo, TableFunctionInfo, VTab};

/// The C API version the extension asks the loading DuckDB for: the stable
/// API's first version, as FineType's extension asks.
const MIN_DUCKDB_VERSION: &str = "v1.2.0";

/// Rows per output chunk: DuckDB's standard vector size.
const CHUNK_ROWS: usize = 2048;

/// One table function, by its SQL name.
trait Named {
    const NAME: &'static str;
}

macro_rules! function {
    ($ty:ident, $name:literal) => {
        struct $ty;
        impl Named for $ty {
            const NAME: &'static str = $name;
        }
    };
}

function!(Columns, "dovetail_columns");
function!(Relate, "dovetail_relate");
function!(Roles, "dovetail_roles");
function!(Folds, "dovetail_folds");
function!(Combinations, "dovetail_combinations");

struct DovetailFunction<N>(PhantomData<N>);

struct BindData {
    table: SqlTable,
}

struct InitData {
    next_row: AtomicUsize,
}

impl<N: Named> VTab for DovetailFunction<N> {
    type BindData = BindData;
    type InitData = InitData;

    fn bind(bind: &BindInfo) -> Result<BindData, Box<dyn Error>> {
        let param = bind.get_parameter(0);
        if param.is_null() {
            return Err(format!("{}: the path is NULL", N::NAME).into());
        }
        let arg = param.to_string();
        if open_in_this_process(Path::new(&arg)) {
            return Err(format!(
                "{}: {arg} is open in this process, and reading it here would release \
                 DuckDB's lock on it; detach it, or pass a copy",
                N::NAME
            )
            .into());
        }
        let analysis = Analysis::run(Path::new(&arg), TypingRequest::Best)
            .map_err(|e| format!("{}: {arg}: {e}", N::NAME))?;
        let table = analysis
            .table(N::NAME)
            .ok_or_else(|| format!("{} is not a dovetail table function", N::NAME))?;
        for (name, ty) in &table.columns {
            bind.add_result_column(name, logical_type(*ty));
        }
        bind.set_cardinality(table.rows.len() as u64, true);
        Ok(BindData { table })
    }

    fn init(_: &InitInfo) -> Result<InitData, Box<dyn Error>> {
        Ok(InitData {
            next_row: AtomicUsize::new(0),
        })
    }

    fn func(
        info: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let table = &info.get_bind_data().table;
        let start = info
            .get_init_data()
            .next_row
            .fetch_add(CHUNK_ROWS, Ordering::Relaxed)
            .min(table.rows.len());
        let rows = &table.rows[start..(start + CHUNK_ROWS).min(table.rows.len())];
        for (col, (_, ty)) in table.columns.iter().enumerate() {
            write_column(output, col, *ty, rows.iter().map(|r| &r[col]))?;
        }
        output.set_len(rows.len());
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![LogicalTypeHandle::from(LogicalTypeId::Varchar)])
    }
}

struct EnrichFunction;

impl VTab for EnrichFunction {
    type BindData = BindData;
    type InitData = InitData;

    fn bind(bind: &BindInfo) -> Result<BindData, Box<dyn Error>> {
        let db_param = bind.get_parameter(0);
        if db_param.is_null() {
            return Err("dovetail_enrich: the database path is NULL".into());
        }
        let lake_param = bind.get_parameter(1);
        if lake_param.is_null() {
            return Err("dovetail_enrich: the lake path is NULL".into());
        }
        let db_arg = db_param.to_string();
        let lake_arg = lake_param.to_string();
        if open_in_this_process(Path::new(&db_arg)) {
            return Err(format!(
                "dovetail_enrich: {db_arg} is open in this process, and reading it here would \
                 release DuckDB's lock on it; detach it, or pass a copy"
            )
            .into());
        }
        let spec =
            LakeSpec::parse(&lake_arg).map_err(|e| format!("dovetail_enrich: {lake_arg}: {e}"))?;
        if let Some(local_lake) = spec.local_path() {
            if open_in_this_process(local_lake) {
                return Err(format!(
                    "dovetail_enrich: {} is open in this process, and reading it here would \
                     release DuckDB's lock on it; detach it, or pass a copy",
                    local_lake.display()
                )
                .into());
            }
        }
        let table = enrich_table_for_path(Path::new(&db_arg), &lake_arg, TypingRequest::Best)
            .map_err(|e| format!("dovetail_enrich: {db_arg}: {e}"))?;
        for (name, ty) in &table.columns {
            bind.add_result_column(name, logical_type(*ty));
        }
        bind.set_cardinality(table.rows.len() as u64, true);
        Ok(BindData { table })
    }

    fn init(_: &InitInfo) -> Result<InitData, Box<dyn Error>> {
        Ok(InitData {
            next_row: AtomicUsize::new(0),
        })
    }

    fn func(
        info: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let table = &info.get_bind_data().table;
        let start = info
            .get_init_data()
            .next_row
            .fetch_add(CHUNK_ROWS, Ordering::Relaxed)
            .min(table.rows.len());
        let rows = &table.rows[start..(start + CHUNK_ROWS).min(table.rows.len())];
        for (col, (_, ty)) in table.columns.iter().enumerate() {
            write_column(output, col, *ty, rows.iter().map(|r| &r[col]))?;
        }
        output.set_len(rows.len());
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
        ])
    }
}

/// Whether this process already has `path` open.
///
/// DuckDB locks a database file with POSIX record locks, which belong to the
/// process, and closing any descriptor of the file releases all of them. The
/// run opens and closes the file, so on a file the session has attached it
/// would leave the session writing a file other processes may also open. Each
/// open descriptor is compared with `path` by device and inode.
#[cfg(unix)]
// `st_dev` is `u64` on Linux and `i32` on macOS, so its cast is redundant
// on Linux only.
#[allow(clippy::unnecessary_cast)]
fn open_in_this_process(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    // SAFETY: getrlimit and fstat only write into the structs passed to them.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        let max = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur.min(1 << 16) as libc::c_int
        } else {
            1024
        };
        (0..max).any(|fd| {
            let mut st: libc::stat = std::mem::zeroed();
            libc::fstat(fd, &mut st) == 0
                && st.st_dev as u64 == meta.dev()
                && st.st_ino == meta.ino()
        })
    }
}

/// Elsewhere a lock is not released by another handle's close.
#[cfg(not(unix))]
fn open_in_this_process(_: &Path) -> bool {
    false
}

fn logical_type(ty: SqlType) -> LogicalTypeHandle {
    match ty {
        SqlType::Varchar => LogicalTypeId::Varchar.into(),
        SqlType::Bigint => LogicalTypeId::Bigint.into(),
        SqlType::Double => LogicalTypeId::Double.into(),
        SqlType::Boolean => LogicalTypeId::Boolean.into(),
        SqlType::VarcharList => LogicalTypeHandle::list(&LogicalTypeId::Varchar.into()),
    }
}

/// Copy `cells`, all of type `ty`, into the output's column `col`.
fn write_column<'a>(
    output: &mut DataChunkHandle,
    col: usize,
    ty: SqlType,
    cells: impl ExactSizeIterator<Item = &'a Cell>,
) -> Result<(), Box<dyn Error>> {
    if ty == SqlType::VarcharList {
        let cells: Vec<&Cell> = cells.collect();
        let total: usize = cells
            .iter()
            .map(|c| match c {
                Cell::VarcharList(items) => items.len(),
                _ => 0,
            })
            .sum();
        let mut list = output.list_vector(col);
        let child = list.child(total);
        let mut offset = 0;
        for (row, cell) in cells.into_iter().enumerate() {
            match cell {
                Cell::VarcharList(items) => {
                    for (i, item) in items.iter().enumerate() {
                        child.insert(offset + i, CString::new(item.as_str())?);
                    }
                    list.set_entry(row, offset, items.len());
                    offset += items.len();
                }
                Cell::Null => list.set_null(row),
                other => return Err(mismatch(col, ty, other)),
            }
        }
        list.set_len(total);
        return Ok(());
    }
    let mut vector = output.flat_vector(col);
    for (row, cell) in cells.enumerate() {
        match (ty, cell) {
            (_, Cell::Null) => vector.set_null(row),
            (SqlType::Varchar, Cell::Varchar(s)) => vector.insert(row, CString::new(s.as_str())?),
            // SAFETY: each arm writes the Rust type of its column's DuckDB
            // physical type, inside the chunk's capacity.
            (SqlType::Bigint, Cell::Bigint(v)) => unsafe { vector.as_mut_slice::<i64>()[row] = *v },
            (SqlType::Double, Cell::Double(v)) => unsafe { vector.as_mut_slice::<f64>()[row] = *v },
            (SqlType::Boolean, Cell::Boolean(v)) => unsafe {
                vector.as_mut_slice::<bool>()[row] = *v
            },
            (_, other) => return Err(mismatch(col, ty, other)),
        }
    }
    Ok(())
}

fn mismatch(col: usize, ty: SqlType, cell: &Cell) -> Box<dyn Error> {
    format!("column {col} is {ty:?} but a row holds {cell:?}").into()
}

/// Register the table functions on `con`.
fn register(con: &duckdb::Connection) -> duckdb::Result<()> {
    con.register_table_function::<DovetailFunction<Columns>>(Columns::NAME)?;
    con.register_table_function::<DovetailFunction<Relate>>(Relate::NAME)?;
    con.register_table_function::<DovetailFunction<Roles>>(Roles::NAME)?;
    con.register_table_function::<DovetailFunction<Folds>>(Folds::NAME)?;
    con.register_table_function::<DovetailFunction<Combinations>>(Combinations::NAME)?;
    con.register_table_function::<EnrichFunction>("dovetail_enrich")?;
    Ok(())
}

/// # Safety
/// Called by DuckDB at load with a live extension-info handle and access table.
unsafe fn init_extension(
    info: ffi::duckdb_extension_info,
    access: *const ffi::duckdb_extension_access,
) -> Result<bool, Box<dyn Error>> {
    if !ffi::duckdb_rs_extension_api_init(info, access, MIN_DUCKDB_VERSION)? {
        // The API version did not match; DuckDB already knows why.
        return Ok(false);
    }
    let get_database = (*access)
        .get_database
        .ok_or("DuckDB handed over no get_database function")?;
    let db_ptr = get_database(info);
    if db_ptr.is_null() {
        return Ok(false);
    }
    let con = duckdb::Connection::open_from_raw((*db_ptr).cast())?;
    register(&con)?;
    Ok(true)
}

/// The symbol DuckDB calls to load `dovetail.duckdb_extension`.
///
/// # Safety
/// Called by DuckDB with a live extension-info handle and access table.
#[no_mangle]
pub unsafe extern "C" fn dovetail_init_c_api(
    info: ffi::duckdb_extension_info,
    access: *const ffi::duckdb_extension_access,
) -> bool {
    let loaded = std::panic::catch_unwind(|| init_extension(info, access));
    let error = match loaded {
        Ok(Ok(loaded)) => return loaded,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "dovetail panicked while loading".to_string(),
    };
    if let Some(set_error) = (*access).set_error {
        let message = CString::new(error).unwrap_or_else(|_| c"dovetail failed to load".to_owned());
        set_error(info, message.as_ptr());
    }
    false
}
