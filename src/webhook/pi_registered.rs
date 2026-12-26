//! Check Pi settings after the executor has dropped to the agent account.
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use serde_json::{Map, Value};

pub(super) const ABSENT: u8 = 3;

/// Return only a status to the gateway. Settings can contain secrets.
pub fn status(source: &str) -> ExitCode {
    match registered(source) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(ABSENT),
        Err(_) => ExitCode::FAILURE,
    }
}

fn registered(source: &str) -> anyhow::Result<bool> {
    const LIMIT: usize = 1024 * 1024;
    let home = PathBuf::from(std::env::var_os("HOME").context("No HOME")?);
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(home.join(".pi/agent/settings.json"))
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    anyhow::ensure!(file.metadata()?.is_file(), "Expected regular settings file");
    let mut data = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut data)?;
    anyhow::ensure!(data.len() <= LIMIT, "Settings too large");
    let settings: Map<String, Value> =
        serde_json::from_slice(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data))?;
    let Some(packages) = settings.get("packages") else {
        return Ok(false);
    };
    let packages = packages.as_array().context("Expected packages array")?;
    // Pi reads the entire list, so a match cannot hide a later malformed entry.
    let mut found = false;
    for entry in packages {
        let package = entry
            .as_str()
            .or_else(|| entry.get("source")?.as_str())
            .context("Expected a package string or an object with a string source")?;
        found |= package == source;
    }
    Ok(found)
}
