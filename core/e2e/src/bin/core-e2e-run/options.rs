//! Parse the watchdog timeout and pass selection arguments through to libtest.

use std::ffi::{OsStr, OsString};
use std::num::NonZeroU64;
use std::time::Duration;

use crate::RunResult;

const TIMEOUT_FLAG: &str = "--batch-timeout-secs";
const THREAD_FLAG: &str = "--test-threads";

pub(super) struct Options {
    pub(super) timeout: Duration,
    pub(super) test_args: Vec<OsString>,
    pub(super) help: bool,
}

impl Options {
    pub(super) fn parse(args: impl IntoIterator<Item = OsString>) -> RunResult<Self> {
        let mut args = args.into_iter();
        let mut timeout = Duration::from_mins(5);
        let mut test_args = vec!["--ignored".into()];
        let mut help = false;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("-h" | "--help") => help = true,
                Some(TIMEOUT_FLAG) => {
                    timeout = parse_timeout(args.next().as_deref().and_then(OsStr::to_str))?;
                }
                Some("--") => {
                    test_args.extend(args);
                    break;
                }
                Some("--ignored") => {}
                Some(arg) if arg.starts_with("--batch-timeout-secs=") => {
                    timeout = parse_timeout(arg.split_once('=').map(|(_, value)| value))?;
                }
                _ => test_args.push(arg),
            }
        }
        if !test_args.iter().any(|arg| {
            arg.to_str()
                .is_some_and(|arg| arg == THREAD_FLAG || arg.starts_with("--test-threads="))
        }) {
            test_args.insert(1, "--test-threads=1".into());
        }
        Ok(Self {
            timeout,
            test_args,
            help,
        })
    }
}

fn parse_timeout(seconds: Option<&str>) -> RunResult<Duration> {
    let value = seconds
        .and_then(|seconds| seconds.parse::<NonZeroU64>().ok())
        .ok_or("--batch-timeout-secs requires a positive integer")?;
    Ok(Duration::from_secs(value.get()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_exact_selection_and_defaults_to_sequential_cases() -> RunResult<()> {
        let options = Options::parse(
            [
                "--batch-timeout-secs=20",
                "--exact",
                "scenarios::conversation::history_is_preserved",
            ]
            .map(Into::into),
        )?;
        assert_eq!(options.timeout, Duration::from_secs(20));
        assert_eq!(
            options.test_args,
            [
                "--ignored",
                "--test-threads=1",
                "--exact",
                "scenarios::conversation::history_is_preserved"
            ]
        );
        Ok(())
    }

    #[test]
    fn explicit_threads_and_invalid_timeout() -> RunResult<()> {
        let options =
            Options::parse(["--batch-timeout-secs", "5", "--test-threads", "2"].map(Into::into))?;
        assert_eq!(options.test_args, ["--ignored", "--test-threads", "2"]);
        assert!(Options::parse(["--batch-timeout-secs", "0"].map(Into::into)).is_err());
        assert!(Options::parse(["--batch-timeout-secs"].map(Into::into)).is_err());
        Ok(())
    }
}
