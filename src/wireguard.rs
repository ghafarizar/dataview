//! Brings WireGuard tunnels up and down by name, with the tools of each system. Those need an
//! administrator, so the system asks for the password. It is never seen here.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

/// Every error of `switch` about a tunnel starts with this.
pub const FAILED: &str = "The WireGuard tunnel";

/// The rule of WireGuard itself. It also keeps names harmless inside a command.
pub fn check(name: &str) -> Result<()> {
    let longest = if cfg!(windows) { 32 } else { 15 };
    ensure!(
        name.len() <= longest
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "_=+.-".contains(c)),
        "\"{name}\" is not a WireGuard tunnel name. Use up to {longest} letters, digits and _ = + . -"
    );
    Ok(())
}

pub fn is_up(name: &str) -> bool {
    if check(name).is_err() {
        false
    } else if cfg!(windows) {
        let service = format!("WireGuardTunnel${name}");
        let found = run(Command::new("sc.exe").args(["query", &service]));
        found.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("RUNNING"))
    } else if cfg!(target_os = "macos") {
        Path::new("/var/run/wireguard").join(format!("{name}.name")).exists()
    } else {
        Path::new("/sys/class/net").join(name).exists()
    }
}

/// Blocks until the tunnel is up or down, which includes the time to type the password.
pub fn switch(name: &str, up: bool) -> Result<()> {
    // A second click must not ask for the password again.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    check(name)?;
    if is_up(name) == up {
        return Ok(());
    }
    let word = if up { "up" } else { "down" };
    let failed = || format!("{FAILED} {name} was not brought {word}");
    let out = if cfg!(windows) {
        windows(name, up)
    } else if cfg!(target_os = "macos") {
        // Homebrew puts it in one of the first two.
        let path = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        let script = format!(
            "do shell script \"PATH={path} wg-quick {word} {name} 2>&1\" with administrator privileges"
        );
        run(Command::new("osascript").args(["-e", &script]))
    } else {
        // Without the option it would ask in the terminal the app was started from.
        let wg_quick = ["--disable-internal-agent", "/usr/bin/wg-quick", word, name];
        run(Command::new("pkexec").args(wg_quick))
    };
    let out = out.with_context(failed)?;
    if !out.status.success() {
        bail!("{}: {}", failed(), reason(&out));
    }
    // On Windows a service does the work, after the command has ended.
    for _ in 0..50 {
        if is_up(name) == up {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("{}, but the system gave no reason", failed())
}

/// Does what the WireGuard app does when its button is clicked. There is no wg-quick on Windows.
fn windows(name: &str, up: bool) -> Result<Output> {
    let programs = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    let folder = PathBuf::from(programs).join("WireGuard");
    let app = folder.join("wireguard.exe");
    ensure!(app.exists(), "Install the WireGuard app first, and import the tunnel there");
    let task = if up {
        let config = folder.join(r"Data\Configurations").join(format!("{name}.conf.dpapi"));
        format!("/installtunnelservice \"{}\"", config.display())
    } else {
        format!("/uninstalltunnelservice {name}")
    };
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $p = Start-Process -FilePath '{}' -ArgumentList '{task}' -Verb RunAs -Wait -PassThru; \
         exit $p.ExitCode",
        app.display()
    );
    run(Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &script]))
}

fn run(command: &mut Command) -> Result<Output> {
    // Otherwise a console window flashes up.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000);
    let out = command.stdin(Stdio::null()).output();
    out.with_context(|| format!("Could not start {}", command.get_program().display()))
}

fn reason(out: &Output) -> String {
    // pkexec has a code of its own for this.
    if cfg!(target_os = "linux") && out.status.code() == Some(126) {
        return "the password window was closed".into();
    }
    let text = String::from_utf8_lossy(&out.stderr);
    if text.contains("Not authorized") {
        return "the password was not accepted".into();
    }
    // wg-quick also lists every command it runs.
    let lines: Vec<_> = text.lines().filter(|line| !line.starts_with("[#]")).collect();
    match lines.join("\n").trim() {
        "" => out.status.to_string(),
        text => text.to_string(),
    }
}
