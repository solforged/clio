//! Keys and tokens are not stored. The settings keep a command that prints
//! one, a password manager's for instance, and it runs when a request first
//! needs what it prints.

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

/// Runs `command` and returns what it printed, without the space around it.
pub fn read(command: &[String]) -> Result<String> {
    let (program, args) = command.split_first().context("the key command is empty")?;
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run the key command {program}"))?;
    if !output.status.success() {
        bail!(
            "the key command {program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let printed = String::from_utf8(output.stdout)
        .with_context(|| format!("the key command {program} printed no text"))?;
    let printed = printed.trim();
    ensure!(
        !printed.is_empty(),
        "the key command {program} printed nothing"
    );
    Ok(printed.to_owned())
}
