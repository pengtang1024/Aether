use std::io::{self, Write};
use std::process::ExitCode;

use serde_json::Value;

/// Turn one read outcome from the browser into a process outcome.
///
/// A clean EOF (`Ok(None)`) ends the session successfully. A malformed frame
/// is a browser-controlled protocol error, not EOF: log a diagnostic and fail
/// so the launcher can tell an aborted session from a normal shutdown.
/// Writing a response frame never happens for a read error, so no partial or
/// fabricated JSON response can be mistaken for a protocol reply.
fn process_result<W: Write>(
    result: io::Result<Option<Value>>,
    output: &mut W,
) -> Result<Option<()>, ExitCode> {
    match result {
        Ok(Some(message)) => {
            let response = aether_native_host::handle_message(&message);
            aether_native_host::write_message(output, &response).map_err(|error| {
                eprintln!("failed to write native message: {error}");
                ExitCode::FAILURE
            })?;
            Ok(Some(()))
        }
        Ok(None) => Ok(None),
        Err(error) => {
            eprintln!("malformed native message: {error}");
            Err(ExitCode::FAILURE)
        }
    }
}

fn main() -> ExitCode {
    use std::io::{stdin, stdout};

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "--version") {
        println!("aether-native-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if let Some(index) = args.iter().position(|arg| arg == "--url") {
        let Some(url) = args.get(index + 1) else {
            eprintln!("--url needs a value");
            return ExitCode::FAILURE;
        };
        let response = aether_native_host::handle_message(&serde_json::json!({
            "type": "add",
            "url": url,
        }));
        if response.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
            println!("{}", response);
            return ExitCode::SUCCESS;
        }
        eprintln!("{}", response);
        return ExitCode::FAILURE;
    }

    let mut input = stdin();
    let mut output = stdout();
    loop {
        let result = aether_native_host::read_message(&mut input);
        match process_result(result, &mut output) {
            Ok(Some(())) => {}
            Ok(None) => return ExitCode::SUCCESS,
            Err(code) => return code,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn clean_eof_is_success() {
        let mut output = Vec::new();
        assert_eq!(
            process_result(Ok(None), &mut output),
            Ok(None),
            "a clean EOF must keep the previous clean-shutdown semantics"
        );
        assert!(output.is_empty());
    }

    #[test]
    fn read_error_is_failure() {
        let error = io::Error::new(
            io::ErrorKind::InvalidData,
            "native message has an invalid length",
        );
        let mut output = Vec::new();
        assert_eq!(
            process_result(Err(error), &mut output),
            Err(ExitCode::FAILURE),
            "a malformed frame must not be treated as EOF"
        );
        assert!(
            output.is_empty(),
            "no fabricated response frame should be emitted on a read error"
        );
    }

    #[test]
    fn successful_frame_is_processed_and_keeps_loop_running() {
        let mut output = Vec::new();
        let frame = Some(serde_json::json!({"type": "unknown-for-test"}));
        assert_eq!(process_result(Ok(frame), &mut output), Ok(Some(())));
        let mut cursor = Cursor::new(output);
        let response = aether_native_host::read_message(&mut cursor)
            .unwrap()
            .expect("response frame");
        assert_eq!(response["ok"], false);
        assert_eq!(
            aether_native_host::read_message(&mut cursor).unwrap(),
            None,
            "exactly one response frame should be written"
        );
    }

    #[test]
    fn write_failure_is_failure() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("closed pipe"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            process_result(
                Ok(Some(serde_json::json!({"type": "unknown-for-test"}))),
                &mut FailingWriter,
            ),
            Err(ExitCode::FAILURE),
            "write failures must keep failing the process"
        );
    }
}
