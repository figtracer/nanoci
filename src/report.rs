//! `NANOCI_REPORT=FILE`: each `nanoci run` appends one JSON line to FILE with its outcome.
//!
//! Benchmarks and scripts read this instead of parsing the notes on stderr. The line is one
//! `O_APPEND` write, so concurrent runs never interleave.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

pub const ENV_REPORT: &str = "NANOCI_REPORT";
const VERSION: u32 = 1;

pub enum Value {
    Str(String),
    Num(u64),
    Bool(bool),
}

static FIELDS: Mutex<Vec<(&'static str, Value)>> = Mutex::new(Vec::new());

pub fn set(name: &'static str, value: Value) {
    let mut fields = FIELDS.lock().unwrap_or_else(|poison| poison.into_inner());
    fields.retain(|(existing, _)| *existing != name);
    fields.push((name, value));
}

pub fn str(name: &'static str, value: impl Into<String>) {
    set(name, Value::Str(value.into()));
}

pub fn num(name: &'static str, value: u64) {
    set(name, Value::Num(value));
}

pub fn flag(name: &'static str, value: bool) {
    set(name, Value::Bool(value));
}

/// Writes the line if `NANOCI_REPORT` is set. Failures only warn: the report never changes
/// the exit code of the command.
pub fn finish(exit: i32, wall_ms: u64) {
    let Some(path) = std::env::var_os(ENV_REPORT).filter(|path| !path.is_empty()) else {
        return;
    };
    let fields = FIELDS.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut line = format!("{{\"report\":{VERSION},\"exit\":{exit},\"wall_ms\":{wall_ms}");
    for (name, value) in fields.iter() {
        line.push_str(&format!(",\"{name}\":"));
        match value {
            Value::Str(text) => escape(&mut line, text),
            Value::Num(number) => line.push_str(&number.to_string()),
            Value::Bool(flag) => line.push_str(if *flag { "true" } else { "false" }),
        }
    }
    line.push_str("}\n");
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(line.as_bytes()));
    if let Err(error) = written {
        eprintln!("nanoci: {ENV_REPORT} {}: {error}", path.to_string_lossy());
    }
}

fn escape(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}
