//! `--progress FILE|-` (#141): progress and results as JSON lines for another program. The format is the contract in
//! docs/progress.md. Without the flag nothing here writes anything.
use std::io::Write;
use std::sync::{Mutex, OnceLock};

struct Sink {
    out: Mutex<Box<dyn Write + Send>>,
    stdout: bool,
}

static SINK: OnceLock<Sink> = OnceLock::new();
static INPUT: OnceLock<String> = OnceLock::new();

/// The human lines on stdout, left out when stdout carries the JSON.
macro_rules! say {
    ($($a:tt)*) => {
        if !$crate::progress::owns_stdout() {
            println!($($a)*);
        }
    };
}

pub fn open(target: &str) -> Result<(), String> {
    let stdout = target == "-";
    let out: Box<dyn Write + Send> = if stdout {
        Box::new(std::io::stdout())
    } else if target.to_ascii_lowercase().ends_with(".pdf") {
        // a forgotten value would make the input PDF the progress file and truncate it
        return Err(format!("--progress: refusing to write to a .pdf file: {target}"));
    } else {
        Box::new(std::fs::File::create(target).map_err(|e| format!("--progress {target}: {e}"))?)
    };
    SINK.set(Sink { out: Mutex::new(out), stdout }).map_err(|_| "--progress given twice".to_string())?;
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        error(&info.to_string());
    }));
    Ok(())
}

pub fn on() -> bool {
    SINK.get().is_some()
}

pub fn owns_stdout() -> bool {
    SINK.get().is_some_and(|s| s.stdout)
}

/// The input path, named in `start` and `error`.
pub fn input(path: &str) {
    let _ = INPUT.set(path.to_string());
}

pub fn start(pages: usize) {
    emit(|| format!(r#"{{"event":"start","file":{},"pages":{pages}}}"#, file()));
}

pub fn page(page: usize) {
    emit(|| format!(r#"{{"event":"page","page":{page}}}"#));
}

/// The warning (if any pages need a look), then the result, which is always the last line of a successful run.
pub fn result(output: Option<&str>, in_bytes: usize, out_bytes: usize, review: &[usize]) {
    if !review.is_empty() {
        let pages: Vec<String> = review.iter().map(usize::to_string).collect();
        emit(|| format!(r#"{{"event":"warning","reason":"unsplit_double_page","pages":[{}]}}"#, pages.join(",")));
    }
    let status = if output.is_some() { "written" } else { "not_smaller" };
    let output = output.map_or("null".to_string(), quote);
    emit(|| format!(r#"{{"event":"result","status":"{status}","output":{output},"input_bytes":{in_bytes},"output_bytes":{out_bytes}}}"#));
}

pub fn error(message: &str) {
    emit(|| format!(r#"{{"event":"error","file":{},"message":{}}}"#, file(), quote(message)));
}

fn file() -> String {
    INPUT.get().map_or("null".to_string(), |f| quote(f))
}

fn emit(line: impl FnOnce() -> String) {
    let Some(sink) = SINK.get() else { return };
    // a reader that went away must not stop the conversion, so write errors are ignored
    if let Ok(mut out) = sink.out.lock() {
        let _ = writeln!(out, "{}", line()).and_then(|()| out.flush());
    }
}

fn quote(s: &str) -> String {
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => q.extend(['\\', c]),
            '\n' => q.push_str("\\n"),
            c if c < ' ' => q.push_str(&format!("\\u{:04x}", c as u32)),
            c => q.push(c),
        }
    }
    q + "\""
}

#[cfg(test)]
mod tests {
    #[test]
    fn quote_escapes_json() {
        assert_eq!(super::quote("a \"b\" \\ c\n\u{1}å"), r#""a \"b\" \\ c\n\u0001å""#);
    }
}
