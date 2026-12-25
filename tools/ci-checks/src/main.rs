use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use ci_checks::{run_os, Failure, USAGE};

fn write_output(mut output: impl Write, message: &str) -> Result<(), Failure> {
    output
        .write_all(message.as_bytes())
        .and_then(|()| output.flush())
        .map_err(|error| Failure::Error(format!("set-shas: cannot write stdout: {error}")))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run_os(&args).and_then(|output| write_output(io::stdout().lock(), &output)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            let _ = writeln!(io::stderr().lock(), "{USAGE}\nset-shas: error: {message}");
            ExitCode::from(2)
        }
        Err(Failure::Error(message)) => {
            let _ = writeln!(io::stderr().lock(), "{message}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenOutput {
        fail_on_flush: bool,
    }

    impl Write for BrokenOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_on_flush {
                Ok(bytes.len())
            } else {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                Err(io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn stdout_write_and_flush_failures_are_controlled() {
        for fail_on_flush in [false, true] {
            let result = write_output(BrokenOutput { fail_on_flush }, USAGE);
            assert!(matches!(result, Err(Failure::Error(message)) if message.contains("stdout")));
        }
    }
}
