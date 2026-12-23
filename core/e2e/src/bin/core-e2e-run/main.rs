//! Compile and supervise the black-box Core test process.

mod batch;
mod cargo;
mod options;
mod process;

use std::env;
use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use core_e2e::{BATCH_DIR_ENV, BATCH_ID_ENV, BATCH_TEMP_ENV};
use tokio::process::Command;

use self::batch::Batch;
use self::options::Options;

type RunResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run(Options::parse(env::args_os().skip(1))).await {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "core-e2e-run: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(options: RunResult<Options>) -> RunResult<ExitCode> {
    let options = options?;
    if options.help {
        writeln!(
            io::stdout().lock(),
            "Usage: core-e2e-run [--batch-timeout-secs SECONDS] [LIBTEST_ARGS...]"
        )?;
        return Ok(ExitCode::SUCCESS);
    }

    let workspace = workspace()?;
    let executable = cargo::compile(&workspace)?;
    let batch = Batch::start(&workspace, &options)?;
    let _ = writeln!(
        io::stdout().lock(),
        "batch_id={} report_dir={}",
        batch.id,
        batch.directory.display(),
    );
    let mut child = Command::new(executable);
    child
        .current_dir(workspace)
        .args(&options.test_args)
        .env(BATCH_ID_ENV, &batch.id)
        .env(BATCH_DIR_ENV, &batch.directory)
        .env(BATCH_TEMP_ENV, batch.temp.path());
    let result = process::supervise(child, options.timeout).await;
    batch.finish(result)
}

fn workspace() -> io::Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .skip(1)
        .find(|path| {
            std::fs::read_to_string(path.join("Cargo.toml"))
                .is_ok_and(|contents| contents.contains("[workspace]"))
        })
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("cannot locate the Vela workspace"))
}
