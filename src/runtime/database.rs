//! `/database` and `/database/query`: BYOND's built-in SQLite.
//!
//! Both types are ordinary DM classes compiled from BYOND's built-in stddef (their procs
//! live in every `.dmb`); each proc calls `_dm_database(src, op, ...)`, which is opcode
//! 0x12b `Database` with the argument count as its operand. The `op` numbers are the
//! stddef's `DATABASE_*` defines. This module keeps the native side: one SQLite
//! connection per `/database` object and one statement per query, keyed by object id.
//!
//! Behaviour measured on dd.exe 516.1667 (tests/probes_diff/dbsqlite):
//! - `Open` creates missing folders, opens the file, and switches it to WAL. dd.exe embeds
//!   SQLite 3.7.12.1, whose default page size is 1024, so a new file gets that page size
//!   here too. A failed `PRAGMA` (a file that is not a database) is not an error until a
//!   query touches the file. `Open("")` or a non-text name opens nothing. When the open
//!   itself fails (the name is a folder) the database keeps SQLite's code and message
//!   and no connection, so queries on it report 21 (misuse) and "out of memory".
//! - A query's text is built by `Add`: each `?` in the added text, quoted or not, is
//!   replaced by the next argument as an SQL literal (text in single quotes with `'`
//!   doubled; a number as an integer when it is whole and fits 32 bits, otherwise `%g`;
//!   anything else `NULL`). `?`s beyond the arguments stay parameters (bound to NULL).
//!   Text goes to SQLite as BYOND's bytes: a text macro (`\improper`, `\red`) is the
//!   marker 0xFF and a code byte. rustyond's strings hold that marker as U+FFFD, so a
//!   U+FFFD before a code from 0x01 to 0x2D becomes 0xFF again (`sql_bytes`). The text
//!   ends at a NUL (dd.exe passes a C string; DM text cannot hold one anyway).
//!   `Add` appends to the text, unless the query has executed since the last `Add`, in
//!   which case it starts over. `Add` drops the statement and clears the query's error.
//! - `Execute` prepares the text and steps it once, so `INSERT`/`UPDATE` run then. It
//!   returns 0 when the text is empty or the prepare fails, otherwise 1 (even when the
//!   step fails). Only the first statement of the text runs. Errors are SQLite's primary
//!   code and `sqlite3_errmsg`, set on both the query and its database; a successful
//!   step clears both to 0 and "".
//! - `NextRow` returns the row `Execute` stepped to first, then steps. After the last
//!   row it returns 0 once and then SQLite's auto-reset starts the rows over.
//!   `GetColumn`/`GetRowData` values exist only after `NextRow` returned 1: integers and
//!   reals become numbers (through a double, so precision is a float's), text stays
//!   text, NULL and blobs are null. Text is cut at a NUL. It is kept byte for byte when
//!   it is well-formed UTF-8 apart from markers (0xFF with a code from 0x01 to 0x2D,
//!   0xFF 0xFF, a final 0xFF); dd.exe's check refuses overlong forms but takes
//!   surrogates and leads up to 0xF7. Otherwise every byte outside a marker is read
//!   through the ANSI code page, valid sequences included (`dd_text_bytes`).
//! - `RowsAffected` is `sqlite3_changes` of the connection at the time of the call (the
//!   last statement on that database, not this query's), or 0 with no statement.
//! - `Columns(n)` (1-based; the stddef passes n-1) is that column's name or "" out of
//!   range; any non-number argument gives the list of names.
//! - `Execute` against a value that is not an opened `/database` is the runtime error
//!   `Bad database`. After `Close` the native handle is gone and `Execute` reports 21
//!   (misuse) with "out of memory", which is `sqlite3_errmsg` of a closed handle.
//! - `"[db]"` is the database's full file path ("" before `Open` and after `Close`);
//!   `"[query]"` is the query's text.
//!
//! - The world ending closes every open connection (`Drop for DatabaseStore`), so the
//!   `-wal` and `-shm` files go away as on dd.exe (tests/dd_worlds/db_exit.dme).
//! - The stddef's 15 `_dm_database` call sites (`dmb_opcodes.py <dmb> --only 0x12b`)
//!   use only ops 0-5, 8-12 and 16-18; any other op is diagnosed and returns null.
//!
//! Known differences: rustyond links a current SQLite, not 3.7.12.1, so error messages
//! that changed since 2012 differ: a UNIQUE violation is "UNIQUE constraint failed: u.v"
//! here and "column v is not unique" on dd.exe; an unfinished statement is "incomplete
//! input" here. `SELECT 1` on a file that is not a database fails here and runs on
//! dd.exe. SQL features newer than 3.7.12 work here only. dd.exe crashes (heap
//! corruption, 0xc0000374) on the second close (`Close`, `Open` of an open database, or
//! `del`) of a database a query ran on (tests/dd_worlds/db_second_close.dme); rustyond
//! reports it and carries on. Closing a database finalizes its queries' statements here,
//! so they read as closed. A `file` argument to `Add` (dd.exe writes a blob of its
//! internal resource reference) becomes `NULL` with a diagnostic. Text from SQLite that
//! dd.exe keeps raw but a Rust string cannot hold (a lone 0xFF, 0xFF 0xFF, a surrogate,
//! a code point past U+10FFFF) reads as U+FFFD, with a diagnostic.
//!
//! Not here, and not investigated to completion: the legacy MySQL built-ins
//! `_dm_db_new_con`, `_dm_db_connect`, `_dm_db_new_query`, `_dm_db_execute`,
//! `_dm_db_next_row`, `_dm_db_error_msg`, `_dm_db_close`, `_dm_db_is_connected`,
//! `_dm_db_rows_affected`, `_dm_db_row_count`, `_dm_db_quote` and `_dm_db_columns`
//! (opcodes 0xe9-0xf4; byond-re `ghidra/annotated/interp/OPCODES.md` has their stack
//! effects, at medium confidence: connect pops 6, execute 5, next_row 3, quote and
//! columns 2, the rest 1). What is known, from byond-re's function metadata
//! (`ghidra/match/win516.jsonl`): one function, 0x102bbd10, names `libmariadb.dll` and
//! `libmysql.dll` and 19 C API functions (`mysql_init`, `mysql_real_connect`,
//! `mysql_query`, `mysql_store_result`, `mysql_use_result`, `mysql_fetch_row`,
//! `mysql_fetch_lengths`, `mysql_fetch_field_direct`, `mysql_field_count`,
//! `mysql_num_rows`, `mysql_affected_rows`, `mysql_insert_id`, `mysql_data_seek`,
//! `mysql_free_result`, `mysql_real_escape_string`, `mysql_errno`, `mysql_error`,
//! `mysql_close`, `mysql_get_client_info`), so dd.exe loads the client library at run
//! time; nearby functions hold "Invalid database identifier: %s", "not connected",
//! "cursor incapable" and a `'%4d-%02d-%02d %02d:%02d:%02d'` date format. Which library
//! it tries first, the dbi string format, the cursor and conversion arguments and what
//! next_row writes into its list are unknown: the handlers (FUN_10134ee0, FUN_10134f80,
//! FUN_10135010) and the DMDB helpers are not annotated. Implementing them needs those
//! functions decompiled and a MySQL or MariaDB server with a 64-bit client library to
//! probe against.

use super::state::{Frame, Val, Vm};
use rusqlite::ffi;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_int;
use std::ptr;

const OPEN: i32 = 0;
const CLOSE: i32 = 1;
const ERROR_CODE: i32 = 2;
const ERROR: i32 = 3;
const QUERY_CLEAR: i32 = 4;
const QUERY_ADD: i32 = 5;
const QUERY_EXEC: i32 = 8;
const QUERY_NEXT: i32 = 9;
const QUERY_ABORT: i32 = 10;
const QUERY_RESET: i32 = 11;
const QUERY_ROWS_AFFECTED: i32 = 12;
const ROW_COLUMN_NAMES: i32 = 16;
const ROW_COLUMN_VALUE: i32 = 17;
const ROW_LIST: i32 = 18;

/// dd.exe 516.1667 crashes on the second close of a /database that a query ran on:
/// `Close`, `Open` while it is open, or `del` (closing a never-used one is fine).
/// Reproduced by tests/dd_worlds/db_second_close.dme (tools/scripts/dd_world.py).
pub(crate) const SECOND_CLOSE: &str = "this /database was already closed or reopened after a query ran on it; closing it again crashes dd.exe 516.1667, rustyond carries on";

/// The native side of one `/database`: its connection (null once closed) and last error.
struct Db {
    handle: *mut ffi::sqlite3,
    path: String,
    code: i32,
    message: String,
    /// A query executed against this database.
    used: bool,
    /// Closed or reopened since a query used it: the next close crashes dd.exe.
    armed: bool,
}

/// The native side of one `/database/query`.
struct Query {
    text: String,
    /// `text` as the bytes SQLite gets (see `sql_bytes`).
    sql: Vec<u8>,
    /// The query executed since the last `Add`; the next `Add` starts a new text.
    executed: bool,
    stmt: *mut ffi::sqlite3_stmt,
    /// The `/database` object and connection the statement was prepared on.
    db: u32,
    handle: *mut ffi::sqlite3,
    /// `Execute` stepped to a row that the first `NextRow` hands out.
    pending_row: bool,
    /// `NextRow` returned 1 and the statement sits on that row.
    on_row: bool,
    code: i32,
    message: String,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            text: String::new(),
            sql: Vec::new(),
            executed: false,
            stmt: ptr::null_mut(),
            db: 0,
            handle: ptr::null_mut(),
            pending_row: false,
            on_row: false,
            code: 0,
            message: String::new(),
        }
    }
}

impl Query {
    fn finalize(&mut self) {
        if !self.stmt.is_null() {
            // SAFETY: `stmt` came from sqlite3_prepare_v2 and is finalized only here.
            unsafe { ffi::sqlite3_finalize(self.stmt) };
        }
        self.stmt = ptr::null_mut();
        self.handle = ptr::null_mut();
        self.pending_row = false;
        self.on_row = false;
    }
}

#[derive(Default)]
pub(crate) struct DatabaseStore {
    dbs: RefCell<HashMap<u32, Db>>,
    queries: RefCell<HashMap<u32, Query>>,
    /// Kind of each class asked about: every object rendered as text asks.
    kinds: RefCell<HashMap<u32, Option<Kind>>>,
}

impl DatabaseStore {
    /// Drops a deleted object's native state: a query's statement, or a database's
    /// connection (ending the statements of its queries first).
    pub(crate) fn forget(&self, id: u32) {
        if let Some(mut q) = self.queries.borrow_mut().remove(&id) {
            q.finalize();
        }
        let Some(mut db) = self.dbs.borrow_mut().remove(&id) else { return };
        self.end_statements(id);
        close_handle(&mut db);
    }

    /// Finalizes every statement prepared on database `id`, so its queries read as
    /// closed (in dd.exe they would point at a closed connection).
    fn end_statements(&self, id: u32) {
        for q in self.queries.borrow_mut().values_mut() {
            if q.db == id && !q.stmt.is_null() {
                q.finalize();
            }
        }
    }

    /// Whether deleting object `id` now would crash dd.exe (see `SECOND_CLOSE`).
    pub(crate) fn delete_crashes(&self, id: u32) -> bool {
        self.dbs.borrow().get(&id).is_some_and(|db| db.armed)
    }

    /// `Close`, or the close inside `Open` of an open database. Returns whether dd.exe
    /// would crash here.
    fn close(&self, id: u32, opening: bool) -> bool {
        let mut dbs = self.dbs.borrow_mut();
        let Some(db) = dbs.get_mut(&id) else { return false };
        if opening && db.handle.is_null() {
            return false;
        }
        let crashes = db.armed;
        db.armed |= db.used;
        self.end_statements(id);
        close_handle(db);
        crashes
    }

    /// `"[x]"` for a database (its path) or a query (its text).
    pub(crate) fn display(&self, id: u32) -> Option<String> {
        if let Some(q) = self.queries.borrow().get(&id) {
            return Some(q.text.clone());
        }
        self.dbs.borrow().get(&id).map(|db| db.path.clone())
    }
}

/// The world ending closes every connection still open, after finalizing every
/// statement, so SQLite checkpoints the WAL and removes the `-wal` and `-shm` files.
impl DatabaseStore {
    /// Finalize every statement and close every connection, as dd.exe does at
    /// world end (SQLite then checkpoints the WAL and removes -wal/-shm). Also
    /// called before a shutdown ends the process, which skips `Drop`.
    pub(crate) fn close_all(&self) {
        for q in self.queries.borrow_mut().values_mut() {
            q.finalize();
        }
        for db in self.dbs.borrow_mut().values_mut() {
            close_handle(db);
        }
    }
}

impl Drop for DatabaseStore {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn close_handle(db: &mut Db) {
    if !db.handle.is_null() {
        // SAFETY: every statement on this handle was finalized by `end_statements`.
        unsafe { ffi::sqlite3_close(db.handle) };
    }
    db.handle = ptr::null_mut();
}

/// `sqlite3_errmsg` of a handle; a null handle gives SQLite's "out of memory".
fn errmsg(handle: *mut ffi::sqlite3) -> String {
    // SAFETY: sqlite3_errmsg accepts null and returns a static or handle-owned string.
    unsafe {
        let msg = ffi::sqlite3_errmsg(handle);
        if msg.is_null() { String::new() } else { CStr::from_ptr(msg).to_string_lossy().into_owned() }
    }
}

fn cstr_text(p: *const std::os::raw::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: SQLite returns NUL-terminated UTF-8.
    unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() }
}

/// A number as dd.exe writes it into query text: whole numbers that fit 32 bits as
/// integers, everything else through `%g`.
pub(crate) fn sql_number(v: f32) -> String {
    let d = f64::from(v);
    if d.is_finite() && d == d.trunc() && (-2147483648.0..2147483648.0).contains(&d) {
        return format!("{}", d as i64);
    }
    super::execute::format_sigfigs(v, 6.0)
}

/// Replaces each `?` of `chunk` with the next of `params`, while any remain.
fn substitute(chunk: &str, params: &[String]) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut next = params.iter();
    for c in chunk.chars() {
        if c == '?' && let Some(p) = next.next() {
            out.push_str(p);
            continue;
        }
        out.push(c);
    }
    out
}

/// `substitute` on the bytes that go to SQLite (a `?` byte is never inside a UTF-8
/// sequence or a marker).
fn substitute_bytes(chunk: &[u8], params: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunk.len());
    let mut next = params.iter();
    for &b in chunk {
        if b == b'?' && let Some(p) = next.next() {
            out.extend_from_slice(p);
            continue;
        }
        out.push(b);
    }
    out
}

/// Length of a BYOND text-macro marker at the start of `bytes` (0xFF and a code byte
/// from 0x01 to 0x2D, or 0xFF 0xFF; a 0xFF ending the text stands alone), or 0.
fn marker_len(bytes: &[u8]) -> usize {
    match bytes {
        [0xFF] => 1,
        [0xFF, 0x01..=0x2D | 0xFF, ..] => 2,
        _ => 0,
    }
}

/// Length of the well-formed UTF-8 sequence at the start of `bytes` as dd.exe checks
/// it, or 0. Overlong forms are refused; surrogates and leads up to 0xF7 are not.
fn utf8_len(bytes: &[u8]) -> usize {
    let cont = |i: usize, lo: u8| bytes.get(i).is_some_and(|&b| (lo..=0xBF).contains(&b));
    match bytes.first() {
        Some(0x00..=0x7F) => 1,
        Some(0xC2..=0xDF) if cont(1, 0x80) => 2,
        Some(&lead @ 0xE0..=0xEF) if cont(1, if lead == 0xE0 { 0xA0 } else { 0x80 }) && cont(2, 0x80) => 3,
        Some(&lead @ 0xF0..=0xF7)
            if cont(1, if lead == 0xF0 { 0x90 } else { 0x80 }) && cont(2, 0x80) && cont(3, 0x80) =>
        {
            4
        }
        _ => 0,
    }
}

/// Text from SQLite as dd.exe turns it into a string: up to the first NUL; kept as it is
/// when it is well-formed UTF-8 apart from text-macro markers, otherwise every byte
/// outside a marker is read through the ANSI code page.
fn dd_text_bytes(bytes: &[u8]) -> Vec<u8> {
    let bytes = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
    let mut i = 0;
    while i < bytes.len() {
        let n = marker_len(&bytes[i..]).max(utf8_len(&bytes[i..]));
        if n == 0 {
            break;
        }
        i += n;
    }
    if i == bytes.len() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len() * 2);
    let mut i = 0;
    while i < bytes.len() {
        let n = marker_len(&bytes[i..]);
        if n > 0 {
            out.extend_from_slice(&bytes[i..i + n]);
            i += n;
            continue;
        }
        let b = bytes[i];
        if b < 0x80 {
            out.push(b);
        } else {
            let mut buf = [0; 4];
            out.extend_from_slice(super::text::ansi_character(b).encode_utf8(&mut buf).as_bytes());
        }
        i += 1;
    }
    out
}

/// rustyond holds BYOND's text-macro marker byte 0xFF as U+FFFD (strings are Rust
/// strings), so a U+FFFD before a marker code goes into SQL as the raw byte again.
fn sql_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{fffd}' && chars.peek().is_some_and(|&n| ('\u{1}'..='\u{2d}').contains(&n)) {
            out.push(0xFF);
            continue;
        }
        let mut buf = [0; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    out
}

/// dd.exe's text bytes as a rustyond string (markers as U+FFFD and the code byte), and
/// whether bytes were lost: a lone 0xFF, 0xFF 0xFF, a UTF-8 surrogate or a code point
/// past U+10FFFF, which dd.exe keeps raw and a Rust string cannot hold.
fn text_from_dd_bytes(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut lossy = false;
    let mut i = 0;
    while i < bytes.len() {
        if let [0xFF, code @ 0x01..=0x2D, ..] = bytes[i..] {
            out.push('\u{fffd}');
            out.push(char::from(code));
            i += 2;
            continue;
        }
        let n = utf8_len(&bytes[i..]).max(1);
        match std::str::from_utf8(&bytes[i..i + n]) {
            Ok(s) => out.push_str(s),
            Err(_) => {
                out.push('\u{fffd}');
                lossy = true;
            }
        }
        i += n;
    }
    (out, lossy)
}

/// Which native kind an object is, by its class chain.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Database,
    Query,
}

impl Vm<'_> {
    fn database_kind(&self, v: Val) -> Option<Kind> {
        if v.tag != 0x29 {
            return None;
        }
        let class = self.heap().allocated_class(v.data)?;
        if let Some(&kind) = self.database_store.kinds.borrow().get(&class) {
            return kind;
        }
        let kind = self.class_database_kind(class as usize);
        self.database_store.kinds.borrow_mut().insert(class, kind);
        kind
    }

    fn class_database_kind(&self, mut class: usize) -> Option<Kind> {
        for _ in 0..64 {
            match self.class_paths.get(class).map(String::as_str) {
                Some("/database/query") => return Some(Kind::Query),
                Some("/database") => return Some(Kind::Database),
                None => return None,
                _ => {}
            }
            let parent = *self.world.class_parents.get(class)? as usize;
            if parent == 0xFFFF || parent >= self.class_paths.len() {
                return None;
            }
            class = parent;
        }
        None
    }

    /// `"[x]"` of a /database (its full path, "" before `Open`) or a query (its text).
    pub(crate) fn database_display(&self, v: Val) -> Option<String> {
        self.database_kind(v)?;
        Some(self.database_store.display(v.data).unwrap_or_default())
    }

    fn db_text(&self, text: String) -> Val {
        Val { tag: 0x06, data: self.alloc_string(text) }
    }

    /// One argument of `Add` as an SQL literal: its text and the bytes SQLite gets.
    fn sql_literal(&self, f: &Frame, v: Val) -> (String, Vec<u8>) {
        if v.tag == 0x06 {
            let text = self.render_val(&v);
            let mut bytes = vec![b'\''];
            for b in sql_bytes(&text) {
                bytes.extend_from_slice(if b == b'\'' { b"''" } else { std::slice::from_ref(&b) });
            }
            bytes.push(b'\'');
            return (format!("'{}'", text.replace('\'', "''")), bytes);
        }
        let text = self.sql_literal_text(f, v);
        let bytes = text.clone().into_bytes();
        (text, bytes)
    }

    fn sql_literal_text(&self, f: &Frame, v: Val) -> String {
        match v.tag {
            0x2A => sql_number(v.as_f32()),
            0x0c | 0x27 => {
                self.diagnose(
                    f,
                    "a file argument to /database/query Add() is written as NULL; dd.exe writes a blob of its resource reference"
                        .into(),
                );
                "NULL".into()
            }
            _ => "NULL".into(),
        }
    }

    /// Opcode 0x12b: `_dm_database(src, op, ...)`.
    pub(crate) fn database_op(&self, f: &Frame, args: &[Val]) -> Result<Val, String> {
        let src = args.first().copied().unwrap_or_else(Val::null);
        let op = args.get(1).map_or(-1, |v| v.as_f32() as i32);
        let arg = args.get(2).copied().unwrap_or_else(Val::null);
        let Some(kind) = self.database_kind(src) else {
            self.diagnose(f, format!("_dm_database op {op} on a value that is not a /database"));
            return Ok(Val::null());
        };
        let id = src.data;
        let store = &self.database_store;
        match (kind, op) {
            (Kind::Database, OPEN) => {
                self.database_open(f, id, arg);
                Ok(Val::null())
            }
            (Kind::Database, CLOSE) => {
                if store.close(id, false) {
                    self.diagnose(f, SECOND_CLOSE.into());
                }
                if let Some(db) = store.dbs.borrow_mut().get_mut(&id) {
                    db.code = 0;
                    db.message.clear();
                    db.path.clear();
                }
                Ok(Val::null())
            }
            (Kind::Database, ERROR_CODE) => {
                Ok(Val::num(store.dbs.borrow().get(&id).map_or(0, |db| db.code) as f32))
            }
            (Kind::Database, ERROR) => {
                let message = store.dbs.borrow().get(&id).map(|db| db.message.clone());
                Ok(message.map_or_else(Val::null, |m| self.db_text(m)))
            }
            (Kind::Query, ERROR_CODE) => {
                Ok(Val::num(store.queries.borrow().get(&id).map_or(0, |q| q.code) as f32))
            }
            (Kind::Query, ERROR) => {
                let message = store.queries.borrow().get(&id).map(|q| q.message.clone()).unwrap_or_default();
                Ok(self.db_text(message))
            }
            (Kind::Query, QUERY_CLEAR) => {
                if let Some(q) = store.queries.borrow_mut().get_mut(&id) {
                    q.finalize();
                    q.text.clear();
                    q.sql.clear();
                    q.executed = false;
                }
                Ok(Val::null())
            }
            (Kind::Query, QUERY_ADD) => {
                self.database_add(f, id, arg);
                Ok(Val::null())
            }
            (Kind::Query, QUERY_EXEC) => self.database_execute(id, arg),
            (Kind::Query, QUERY_NEXT) => {
                let mut queries = store.queries.borrow_mut();
                let Some(q) = queries.get_mut(&id).filter(|q| !q.stmt.is_null()) else {
                    return Ok(Val::num(0.0));
                };
                if q.pending_row {
                    q.pending_row = false;
                    q.on_row = true;
                    return Ok(Val::num(1.0));
                }
                // SAFETY: a live statement on a live connection (closing ends statements).
                let rc = unsafe { ffi::sqlite3_step(q.stmt) };
                q.on_row = rc == ffi::SQLITE_ROW;
                if rc != ffi::SQLITE_ROW && rc != ffi::SQLITE_DONE {
                    q.code = rc;
                    q.message = errmsg(q.handle);
                    let (db, code, message) = (q.db, q.code, q.message.clone());
                    drop(queries);
                    if let Some(db) = store.dbs.borrow_mut().get_mut(&db) {
                        db.code = code;
                        db.message = message;
                    }
                    return Ok(Val::num(0.0));
                }
                Ok(Val::num(f32::from(q.on_row)))
            }
            (Kind::Query, QUERY_ABORT) => {
                if let Some(q) = store.queries.borrow_mut().get_mut(&id) {
                    q.finalize();
                }
                Ok(Val::null())
            }
            (Kind::Query, QUERY_RESET) => {
                let mut queries = store.queries.borrow_mut();
                let Some(q) = queries.get_mut(&id).filter(|q| !q.stmt.is_null()) else {
                    return Ok(Val::num(0.0));
                };
                // SAFETY: a live statement.
                unsafe { ffi::sqlite3_reset(q.stmt) };
                q.pending_row = false;
                q.on_row = false;
                Ok(Val::num(1.0))
            }
            (Kind::Query, QUERY_ROWS_AFFECTED) => {
                let queries = store.queries.borrow();
                let changes = queries
                    .get(&id)
                    .filter(|q| !q.stmt.is_null() && !q.handle.is_null())
                    // SAFETY: a live connection.
                    .map_or(0, |q| unsafe { ffi::sqlite3_changes(q.handle) });
                Ok(Val::num(changes as f32))
            }
            (Kind::Query, ROW_COLUMN_NAMES) => {
                let queries = store.queries.borrow();
                let Some(q) = queries.get(&id).filter(|q| !q.stmt.is_null()) else {
                    return Ok(Val::null());
                };
                let names = column_names(q.stmt);
                drop(queries);
                if arg.tag == 0x2A {
                    let index = arg.as_f32();
                    let name = (index >= 0.0)
                        .then(|| names.get(index as usize))
                        .flatten()
                        .cloned()
                        .unwrap_or_default();
                    return Ok(self.db_text(name));
                }
                let items = names.into_iter().map(|n| self.db_text(n)).collect();
                Ok(Val { tag: 0x28, data: f.push_list(items) })
            }
            (Kind::Query, ROW_COLUMN_VALUE) => {
                let queries = store.queries.borrow();
                let Some(q) = queries.get(&id).filter(|q| !q.stmt.is_null() && q.on_row) else {
                    return Ok(Val::null());
                };
                let index = arg.as_f32();
                // SAFETY: a live statement.
                let count = unsafe { ffi::sqlite3_column_count(q.stmt) };
                if !(index >= 0.0 && (index as c_int) < count) {
                    return Ok(Val::null());
                }
                let stmt = q.stmt;
                drop(queries);
                Ok(self.column_value(f, stmt, index as c_int))
            }
            (Kind::Query, ROW_LIST) => {
                let queries = store.queries.borrow();
                let Some(q) = queries.get(&id).filter(|q| !q.stmt.is_null()) else {
                    return Ok(Val::null());
                };
                let (stmt, on_row) = (q.stmt, q.on_row);
                drop(queries);
                let list = f.push_list(Vec::new());
                for (i, name) in column_names(stmt).into_iter().enumerate() {
                    let value = if on_row { self.column_value(f, stmt, i as c_int) } else { Val::null() };
                    let key = self.db_text(name);
                    f.lists().set(list, key, value);
                }
                Ok(Val { tag: 0x28, data: list })
            }
            _ => {
                self.diagnose(f, format!("_dm_database op {op} is not implemented for this type"));
                Ok(Val::null())
            }
        }
    }

    fn database_open(&self, f: &Frame, id: u32, name: Val) {
        if name.tag != 0x06 {
            return;
        }
        let name = self.render_val(&name);
        if name.is_empty() {
            return;
        }
        let store = &self.database_store;
        if store.close(id, true) {
            self.diagnose(f, SECOND_CLOSE.into());
        }
        let (used, armed) = store.dbs.borrow().get(&id).map_or((false, false), |db| (db.used, db.armed));
        let full = std::path::Path::new(&self.base_dir).join(&name);
        if let Some(parent) = full.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let path = absolute_path(&full);
        let mut handle = ptr::null_mut();
        let (code, message) = match CString::new(full.to_string_lossy().into_owned()) {
            Ok(cpath) => {
                // SAFETY: plain open; the handle is closed by close_handle.
                let rc = unsafe {
                    ffi::sqlite3_open_v2(
                        cpath.as_ptr(),
                        &mut handle,
                        ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
                        ptr::null(),
                    )
                };
                if rc == ffi::SQLITE_OK {
                    for pragma in [c"PRAGMA page_size=1024", c"PRAGMA journal_mode=WAL"] {
                        // SAFETY: an open connection and a static statement.
                        unsafe { ffi::sqlite3_exec(handle, pragma.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) };
                    }
                    (0, String::new())
                } else {
                    // dd.exe keeps no handle after a failed open (tests/probes_diff/dbsqlite
                    // t30): later queries see a closed database, misuse and "out of memory".
                    let message = errmsg(handle);
                    // SAFETY: the handle sqlite3_open_v2 returned, closed once here.
                    unsafe { ffi::sqlite3_close(handle) };
                    handle = ptr::null_mut();
                    (rc, message)
                }
            }
            Err(_) => (ffi::SQLITE_CANTOPEN, "unable to open database file".into()),
        };
        store.dbs.borrow_mut().insert(id, Db { handle, path, code, message, used, armed });
    }

    fn database_add(&self, f: &Frame, id: u32, arg: Val) {
        let (chunk, params): (Option<Val>, Vec<Val>) = if arg.tag == 0x28 {
            let items = f.list_items(arg.data);
            (items.first().copied(), items.into_iter().skip(1).collect())
        } else {
            (Some(arg), Vec::new())
        };
        let chunk = chunk.filter(|v| v.tag != 0).map(|v| self.render_val(&v)).unwrap_or_default();
        let (params, param_bytes): (Vec<String>, Vec<Vec<u8>>) =
            params.into_iter().map(|p| self.sql_literal(f, p)).unzip();
        let mut queries = self.database_store.queries.borrow_mut();
        let q = queries.entry(id).or_default();
        q.finalize();
        if q.executed {
            q.text.clear();
            q.sql.clear();
            q.executed = false;
        }
        q.code = 0;
        q.message.clear();
        q.text.push_str(&substitute(&chunk, &params));
        q.sql.extend(substitute_bytes(&sql_bytes(&chunk), &param_bytes));
    }

    fn database_execute(&self, id: u32, db_val: Val) -> Result<Val, String> {
        let store = &self.database_store;
        let db_id = db_val.data;
        let handle = match self.database_kind(db_val) {
            Some(Kind::Database) => store.dbs.borrow().get(&db_id).map(|db| db.handle),
            _ => None,
        };
        let Some(handle) = handle else {
            return Err("Bad database".into());
        };
        let mut queries = store.queries.borrow_mut();
        let q = queries.entry(id).or_default();
        q.finalize();
        if q.text.is_empty() {
            return Ok(Val::num(0.0));
        }
        q.executed = true;
        if let Some(db) = store.dbs.borrow_mut().get_mut(&db_id) {
            db.used = true;
        }
        let set_error = |q: &mut Query, code: i32, message: String| {
            q.code = code;
            q.message = message.clone();
            if let Some(db) = store.dbs.borrow_mut().get_mut(&db_id) {
                db.code = code;
                db.message = message;
            }
        };
        // dd.exe hands SQLite a C string, which ends at a NUL.
        let end = q.sql.iter().position(|&b| b == 0).unwrap_or(q.sql.len());
        let sql = CString::new(&q.sql[..end]).unwrap_or_default();
        let mut stmt = ptr::null_mut();
        let rc = if handle.is_null() {
            ffi::SQLITE_MISUSE
        } else {
            // SAFETY: an open connection; the statement is finalized by Query::finalize.
            unsafe { ffi::sqlite3_prepare_v2(handle, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) }
        };
        if rc != ffi::SQLITE_OK {
            set_error(q, rc, errmsg(handle));
            return Ok(Val::num(0.0));
        }
        q.stmt = stmt;
        q.db = db_id;
        q.handle = handle;
        // A text of only whitespace or comments prepares to no statement; stepping
        // that is SQLite's misuse error while the connection's message stays clean.
        let rc = if stmt.is_null() {
            ffi::SQLITE_MISUSE
        } else {
            // SAFETY: the statement just prepared.
            unsafe { ffi::sqlite3_step(stmt) }
        };
        if rc == ffi::SQLITE_ROW || rc == ffi::SQLITE_DONE {
            q.pending_row = rc == ffi::SQLITE_ROW;
            set_error(q, 0, String::new());
        } else {
            set_error(q, rc, errmsg(handle));
        }
        Ok(Val::num(1.0))
    }

    fn column_value(&self, f: &Frame, stmt: *mut ffi::sqlite3_stmt, i: c_int) -> Val {
        // SAFETY: a live statement on a row, and a column index in range.
        unsafe {
            match ffi::sqlite3_column_type(stmt, i) {
                ffi::SQLITE_INTEGER | ffi::SQLITE_FLOAT => Val::num(ffi::sqlite3_column_double(stmt, i) as f32),
                ffi::SQLITE_TEXT => {
                    let text = ffi::sqlite3_column_text(stmt, i);
                    let len = ffi::sqlite3_column_bytes(stmt, i).max(0) as usize;
                    let bytes = if text.is_null() { &[][..] } else { std::slice::from_raw_parts(text, len) };
                    let raw = dd_text_bytes(bytes);
                    let (text, lossy) = text_from_dd_bytes(&raw);
                    if !lossy && let Some(id) = self.string_ids(&text).into_iter()
                        .find(|&id| self.string_raw.get(id as usize).is_some_and(|known| *known == raw))
                    {
                        return Val { tag: 0x06, data: id };
                    }
                    if lossy {
                        self.diagnose(
                            f,
                            "text from SQLite holds bytes dd.exe keeps raw (a lone 0xFF, a UTF-8 surrogate or a code point past U+10FFFF); rustyond reads them as U+FFFD"
                                .into(),
                        );
                    }
                    self.db_text(text)
                }
                _ => Val::null(),
            }
        }
    }
}

fn column_names(stmt: *mut ffi::sqlite3_stmt) -> Vec<String> {
    // SAFETY: a live statement.
    unsafe {
        let count = ffi::sqlite3_column_count(stmt);
        (0..count).map(|i| cstr_text(ffi::sqlite3_column_name(stmt, i))).collect()
    }
}

/// The full path dd.exe reports for a database file: absolute, `.` and `..` resolved,
/// with the platform's separators.
fn absolute_path(path: &std::path::Path) -> String {
    use std::path::Component;
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = std::path::PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    let text = out.to_string_lossy().into_owned();
    if cfg!(windows) { text.replace('/', "\\") } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_written_into_query_text() {
        // dd.exe 516.1667 (tests/probes_diff/dbsqlite t22).
        assert_eq!(sql_number(16777216.0), "16777216");
        assert_eq!(sql_number(123456789.0), "123456792");
        assert_eq!(sql_number(-2147483648.0), "-2147483648");
        assert_eq!(sql_number(2147483647.0), "2.14748e+09");
        assert_eq!(sql_number(1.0 / 3.0), "0.333333");
        assert_eq!(sql_number(123456.7), "123457");
        assert_eq!(sql_number(1e30), "1e+30");
        assert_eq!(sql_number(0.000001), "1e-06");
        assert_eq!(sql_number(-0.5), "-0.5");
        assert_eq!(sql_number(f32::INFINITY), "inf");
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn text_from_sqlite() {
        // dd.exe 516.1667 (tests/probes_diff/dbsqlite t34, t35); the ANSI page is 1252.
        if cfg!(windows) && super::super::text::ansi_character(0x80) != '\u{20ac}' {
            return;
        }
        for (blob, want) in [
            ("c3a9ff2041", "C3A9FF2041"),
            ("ff16c3a9", "FF16C3A9"),
            ("ff41", "C3BF41"),
            ("c3a9ff41", "C383C2A9C3BF41"),
            ("ff16ff41", "FF16C3BF41"),
            ("80ff", "E282ACFF"),
            ("e08080", "C3A0E282ACE282AC"),
            ("e0a080", "E0A080"),
            ("c1bf", "C381C2BF"),
            ("f8", "C3B8"),
            ("8d", "C28D"),
            ("ff2d", "FF2D"),
            ("ff2e", "C3BF2E"),
            ("ffff41", "FFFF41"),
            ("f5808080", "F5808080"),
        ] {
            assert_eq!(dd_text_bytes(&hex(blob)), hex(want), "{blob}");
        }
    }

    #[test]
    fn query_text_bytes() {
        assert_eq!(sql_bytes("SELECT '\u{fffd}\u{16}Foo'"), b"SELECT '\xff\x16Foo'".to_vec());
        assert_eq!(sql_bytes("x\u{fffd}A"), "x\u{fffd}A".as_bytes().to_vec());
        assert_eq!(substitute_bytes(b"SELECT ?, ?", &[b"'\xff\x16a'".to_vec()]), b"SELECT '\xff\x16a', ?".to_vec());
    }

    #[test]
    fn question_marks_take_arguments_in_order() {
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(substitute("SELECT '?', ?, \"?\"", &p(&["9"])), "SELECT '9', ?, \"?\"");
        assert_eq!(substitute("SELECT ?, ?", &p(&["'x?'", "5"])), "SELECT 'x?', 5");
        assert_eq!(substitute("SELECT ?", &p(&["1", "2"])), "SELECT 1");
    }
}
