//! Per-user background service management for `sace server serve`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Clone, Copy, Debug)]
enum Action {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
    Logs,
}

/// Run a per-user service management command for the current platform.
pub fn run(args: &[String]) -> io::Result<()> {
    const USAGE: &str = "Usage: sace service <install|uninstall|start|stop|restart|status|logs>";
    let action = match args {
        [] => {
            println!("{USAGE}");
            return Ok(());
        }
        [command] => match command.as_str() {
            "install" => Action::Install,
            "uninstall" => Action::Uninstall,
            "start" => Action::Start,
            "stop" => Action::Stop,
            "restart" => Action::Restart,
            "status" => Action::Status,
            "logs" => Action::Logs,
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
        },
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };

    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("could not locate the current user's home directory"))?;
    let sace = std::env::var_os("SACE_HOME")
        .map(std::path::absolute)
        .transpose()?
        .unwrap_or_else(|| home.join(".sace"));
    let data = sace.join("data");
    let logs = sace.join("logs");
    let executable = std::env::current_exe()?;
    let executable = path_text(&executable)?;
    let command_argv = [
        executable,
        "server",
        "serve",
        "--insecure-http",
        "--data-dir",
        path_text(&data)?,
    ];

    match std::env::consts::OS {
        "linux" => linux::run(action, &home, &command_argv),
        "macos" => macos::run(action, &home, &logs, &command_argv),
        "windows" => windows::run(action, &sace, &logs, &command_argv),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sace service supports Linux, macOS, and Windows",
        )),
    }
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "service paths must be UTF-8 without control characters: {}",
                    path.display()
                ),
            )
        })
}

fn install_file(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            if let Err(error) = file.write_all(contents.as_bytes()) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read_to_string(path)? == contents {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists with different settings", path.display()),
            ))
        }
        Err(error) => Err(error),
    }
}

fn require_managed(path: &Path) -> io::Result<bool> {
    match fs::read_to_string(path) {
        Ok(contents) if contents.contains("Managed by sace service.") => Ok(true),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not managed by sace service",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn checked(command: &mut Command) -> io::Result<Output> {
    let output = command.output()?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(command_error(command, &output))
    }
}

fn command_error(command: &Command, output: &Output) -> io::Error {
    let error = String::from_utf8_lossy(&output.stderr);
    io::Error::other(format!(
        "{} failed ({}): {}",
        command.get_program().to_string_lossy(),
        output.status,
        error.trim()
    ))
}

fn print_output(output: &Output) -> io::Result<()> {
    io::stdout().write_all(&output.stdout)
}

fn print_logs(paths: &[PathBuf]) -> io::Result<()> {
    for path in paths {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut tail = std::collections::VecDeque::with_capacity(100);
        for line in BufReader::new(file).split(b'\n') {
            if tail.len() == 100 {
                tail.pop_front();
            }
            tail.push_back(line?);
        }
        let mut out = io::stdout().lock();
        writeln!(out, "{}", path.display())?;
        for line in tail {
            out.write_all(&line)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

/// Wait for a stop request from the Windows Task Scheduler launcher.
pub async fn wait_for_shutdown() {
    if std::env::consts::OS == "windows"
        && let Some(path) = std::env::var_os("SACE_SERVICE_SHUTDOWN_FILE")
        && Path::new(&path).is_absolute()
    {
        loop {
            if matches!(tokio::fs::try_exists(&path).await, Ok(true)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    std::future::pending::<()>().await;
}

mod linux {
    use super::{Action, checked, command_error, install_file, print_output, require_managed};
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::process::Command;

    const NAME: &str = "sace.service";

    pub(super) fn run(action: Action, home: &Path, argv: &[&str]) -> io::Result<()> {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let unit = config_home.join("systemd/user").join(NAME);
        match action {
            Action::Install => {
                install_file(&unit, &render(argv))?;
                systemctl(&["daemon-reload"])?;
                systemctl(&["enable", "--now", NAME])?;
            }
            Action::Uninstall => {
                if require_managed(&unit)? {
                    systemctl(&["disable", "--now", NAME])?;
                    fs::remove_file(unit)?;
                    systemctl(&["daemon-reload"])?;
                }
            }
            Action::Start => systemctl(&["start", NAME])?,
            Action::Stop => systemctl(&["stop", NAME])?,
            Action::Restart => systemctl(&["restart", NAME])?,
            Action::Status => {
                let mut command = Command::new("systemctl");
                command.args([
                    "--user",
                    "show",
                    "--property=LoadState",
                    "--property=ActiveState",
                    NAME,
                ]);
                let output = command.output()?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let state = parse_status(&stdout);
                match state {
                    Some("not installed") => println!("not installed"),
                    Some(state) if output.status.success() => println!("{state}"),
                    _ => return Err(command_error(&command, &output)),
                }
            }
            Action::Logs => {
                let output = checked(Command::new("journalctl").args([
                    "--user",
                    "--user-unit=sace.service",
                    "--lines=100",
                    "--no-pager",
                ]))?;
                print_output(&output)?;
            }
        }
        Ok(())
    }

    fn systemctl(args: &[&str]) -> io::Result<()> {
        checked(Command::new("systemctl").arg("--user").args(args))?;
        Ok(())
    }

    pub(super) fn render(argv: &[&str]) -> String {
        let mut unit = String::from(
            "# Managed by sace service.\n[Unit]\nDescription=SACE server\n\n\
             [Service]\nType=exec\nExecStart=",
        );
        for (index, arg) in argv.iter().enumerate() {
            if index > 0 {
                unit.push(' ');
            }
            unit.push('"');
            if index == 0 {
                unit.push(':');
            }
            for ch in arg.chars() {
                match ch {
                    '\\' | '"' => {
                        unit.push('\\');
                        unit.push(ch);
                    }
                    '%' => unit.push_str("%%"),
                    _ => unit.push(ch),
                }
            }
            unit.push('"');
        }
        unit.push_str("\nRestart=on-failure\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n");
        unit
    }

    pub(super) fn parse_status(text: &str) -> Option<&str> {
        if text.lines().any(|line| line == "LoadState=not-found") {
            return Some("not installed");
        }
        text.lines().find_map(|line| {
            line.strip_prefix("ActiveState=").map(|state| match state {
                "active" => "running",
                "inactive" => "stopped",
                "activating" => "starting",
                "deactivating" => "stopping",
                _ => state,
            })
        })
    }
}

mod macos {
    use super::{
        Action, checked, command_error, install_file, path_text, print_logs, require_managed,
    };
    use std::fmt::Write as _;
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::process::Command;

    const LABEL: &str = "com.sace.server";

    pub(super) fn run(action: Action, home: &Path, logs: &Path, argv: &[&str]) -> io::Result<()> {
        let stdout = logs.join("server.out.log");
        let stderr = logs.join("server.err.log");
        if matches!(action, Action::Logs) {
            return print_logs(&[stdout, stderr]);
        }

        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"));
        let uid = checked(Command::new("/usr/bin/id").arg("-u"))?;
        let uid = String::from_utf8_lossy(&uid.stdout);
        let domain = format!("gui/{}", uid.trim());
        let target = format!("{domain}/{LABEL}");

        match action {
            Action::Install => {
                fs::create_dir_all(logs)?;
                install_file(
                    &plist,
                    &render(argv, path_text(&stdout)?, path_text(&stderr)?),
                )?;
                start(&domain, &target, &plist)?;
            }
            Action::Uninstall => {
                if require_managed(&plist)? {
                    stop(&target)?;
                    fs::remove_file(plist)?;
                }
            }
            Action::Start => start(&domain, &target, &plist)?,
            Action::Stop => {
                if require_managed(&plist)? {
                    stop(&target)?;
                }
            }
            Action::Restart => {
                if require_managed(&plist)? {
                    stop(&target)?;
                }
                start(&domain, &target, &plist)?;
            }
            Action::Status => {
                if let Some(output) = status(&target)? {
                    let raw = String::from_utf8_lossy(&output.stdout);
                    let state = parse_status(&raw).ok_or_else(|| {
                        io::Error::other("launchctl did not report a service state")
                    })?;
                    println!("{state}");
                } else if plist.try_exists()? {
                    println!("stopped");
                } else {
                    println!("not installed");
                }
            }
            Action::Logs => {}
        }
        Ok(())
    }

    fn start(domain: &str, target: &str, plist: &Path) -> io::Result<()> {
        if !require_managed(plist)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "run sace service install first",
            ));
        }
        if status(target)?.is_none() {
            checked(
                Command::new("/bin/launchctl")
                    .args(["bootstrap", domain])
                    .arg(plist),
            )?;
        }
        Ok(())
    }

    fn stop(target: &str) -> io::Result<()> {
        if status(target)?.is_some() {
            checked(Command::new("/bin/launchctl").args(["bootout", target]))?;
        }
        Ok(())
    }

    fn status(target: &str) -> io::Result<Option<std::process::Output>> {
        let mut command = Command::new("/bin/launchctl");
        command.args(["print", target]);
        let output = command.output()?;
        if output.status.success() {
            Ok(Some(output))
        } else if String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("could not find service")
        {
            Ok(None)
        } else {
            Err(command_error(&command, &output))
        }
    }

    pub(super) fn render(argv: &[&str], stdout: &str, stderr: &str) -> String {
        let mut plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <!-- Managed by sace service. -->\n\
             <plist version=\"1.0\"><dict>\n\
             <key>Label</key><string>{LABEL}</string>\n\
             <key>RunAtLoad</key><true/>\n\
             <key>KeepAlive</key><true/>\n\
             <key>ProgramArguments</key><array>\n"
        );
        for arg in argv {
            let _ = writeln!(plist, "<string>{}</string>", escape_xml(arg));
        }
        let _ = writeln!(
            plist,
            "</array>\n<key>StandardOutPath</key><string>{}</string>\n\
             <key>StandardErrorPath</key><string>{}</string>\n</dict></plist>",
            escape_xml(stdout),
            escape_xml(stderr)
        );
        plist
    }

    fn escape_xml(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    pub(super) fn parse_status(text: &str) -> Option<&str> {
        text.lines().find_map(|line| {
            line.trim()
                .strip_prefix("state = ")
                .map(|state| match state {
                    "not running" => "stopped",
                    "spawn scheduled" => "starting",
                    _ => state,
                })
        })
    }
}

mod windows {
    use super::{
        Action, checked, install_file, path_text, print_logs, print_output, require_managed,
    };
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::process::Command;

    const MANAGE_TASK: &str = r"
$ErrorActionPreference = 'Stop'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$name = 'SACE server ' + $sid
$task = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue
function Stop-SaceTask {
    if ($task.State -eq 'Running') {
        for ($i = 0; $i -lt 150; $i++) {
            if ((Get-ScheduledTask -TaskName $name).State -ne 'Running') { return }
            [IO.File]::WriteAllText($env:SACE_SERVICE_SHUTDOWN_FILE, 'stop')
            Start-Sleep -Milliseconds 200
        }
        throw 'Timed out waiting for the SACE scheduled task to stop.'
    }
}
switch ($env:SACE_SERVICE_ACTION) {
    'install' {
        if (-not $task) {
            $commandLine = '-NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File ' +
                [char]34 + $env:SACE_SERVICE_SCRIPT + [char]34
            $run = New-ScheduledTaskAction -Execute ($PSHOME + '\powershell.exe') -Argument $commandLine
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $sid
            $principal = New-ScheduledTaskPrincipal -UserId $sid -LogonType Interactive -RunLevel Limited
            $options = @{
                ExecutionTimeLimit = [TimeSpan]::Zero
                AllowStartIfOnBatteries = $true
                DontStopIfGoingOnBatteries = $true
                MultipleInstances = 'IgnoreNew'
            }
            $settings = New-ScheduledTaskSettingsSet @options
            $registration = @{
                TaskName = $name
                Action = $run
                Trigger = $trigger
                Principal = $principal
                Settings = $settings
            }
            Register-ScheduledTask @registration | Out-Null
        }
        Start-ScheduledTask -TaskName $name
    }
    'uninstall' {
        if ($task) {
            Stop-SaceTask
            Unregister-ScheduledTask -InputObject $task -Confirm:$false
        }
    }
    'start' { Start-ScheduledTask -TaskName $name }
    'stop' { Stop-SaceTask }
    'restart' {
        Stop-SaceTask
        Start-ScheduledTask -TaskName $name
    }
    'status' {
        if ($task) {
            switch ($task.State.ToString()) {
                'Ready' { 'stopped' }
                default { $task.State.ToString().ToLowerInvariant() }
            }
        } else { 'not installed' }
    }
}
";

    pub(super) fn run(
        action: Action,
        sace: &Path,
        logs: &Path,
        argv: &[&str; 6],
    ) -> io::Result<()> {
        let script = sace.join("service.ps1");
        let shutdown = sace.join("service.stop");
        let stdout = logs.join("server.out.log");
        let stderr = logs.join("server.err.log");
        let operation = match action {
            Action::Install => {
                fs::create_dir_all(logs)?;
                install_file(
                    &script,
                    &render(
                        argv,
                        path_text(&stdout)?,
                        path_text(&stderr)?,
                        path_text(&shutdown)?,
                    ),
                )?;
                "install"
            }
            Action::Uninstall => {
                if !require_managed(&script)? {
                    return Ok(());
                }
                "uninstall"
            }
            Action::Start => "start",
            Action::Stop => "stop",
            Action::Restart => "restart",
            Action::Status => "status",
            Action::Logs => return print_logs(&[stdout, stderr]),
        };
        let output = checked(
            Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", MANAGE_TASK])
                .env("SACE_SERVICE_ACTION", operation)
                .env("SACE_SERVICE_SCRIPT", &script)
                .env("SACE_SERVICE_SHUTDOWN_FILE", &shutdown),
        )?;
        if matches!(action, Action::Uninstall) {
            fs::remove_file(script)?;
        }
        print_output(&output)
    }

    pub(super) fn render(argv: &[&str; 6], stdout: &str, stderr: &str, shutdown: &str) -> String {
        let [program, tail @ ..] = argv;
        let arguments = tail
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "\u{feff}# Managed by sace service.\r\n\
             $ErrorActionPreference = 'Stop'\r\n\
             $env:SACE_SERVICE_SHUTDOWN_FILE = {}\r\n\
             [IO.File]::Delete($env:SACE_SERVICE_SHUTDOWN_FILE)\r\n\
             try {{\r\n\
                 $server = Start-Process -FilePath {} -ArgumentList {} -NoNewWindow -Wait -PassThru \
                 -RedirectStandardOutput {} -RedirectStandardError {}\r\n\
                 exit $server.ExitCode\r\n\
             }} finally {{\r\n\
                 [IO.File]::Delete($env:SACE_SERVICE_SHUTDOWN_FILE)\r\n\
             }}\r\n",
            ps_literal(shutdown),
            ps_literal(program),
            ps_literal(&arguments),
            ps_literal(stdout),
            ps_literal(stderr),
        )
    }

    fn ps_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::{linux, macos, windows};

    #[test]
    fn systemd_unit_escapes_each_argument_and_disables_environment_expansion() {
        let binary = "/home/Names & Spaces/sace";
        let data = "/home/Names & Spaces/\"quoted\"\\$HOME%h";
        let unit = linux::render(&[binary, "server", "serve", "--data-dir", data]);

        assert!(unit.contains(concat!(
            "ExecStart=\":/home/Names & Spaces/sace\" \"server\" \"serve\" \"--data-dir\" ",
            "\"/home/Names & Spaces/\\\"quoted\\\"\\\\$HOME%%h\"\n"
        )));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn launchd_plist_keeps_paths_as_separate_escaped_xml_values() {
        let plist = macos::render(
            &["/Users/A & B/sace", "serve", "<\"it's a path\">"],
            "/a & b/stdout",
            "/a & b/stderr",
        );
        assert!(plist.contains("<key>Label</key><string>com.sace.server</string>"));
        assert!(plist.contains(concat!(
            "<string>/Users/A &amp; B/sace</string>\n",
            "<string>serve</string>\n",
            "<string>&lt;&quot;it&apos;s a path&quot;&gt;</string>\n"
        )));
        assert!(plist.contains("<string>/a &amp; b/stdout</string>"));
        assert!(plist.contains("<string>/a &amp; b/stderr</string>"));
    }

    #[test]
    fn task_script_quotes_windows_paths_with_spaces_and_apostrophes() {
        let script = windows::render(
            &[
                r"C:\Users\A & B's\sace.exe",
                "server",
                "serve",
                "--insecure-http",
                "--data-dir",
                r"C:\Users\A & B's\.sace\data",
            ],
            r"C:\Users\A & B's\stdout.log",
            r"C:\Users\A & B's\stderr.log",
            r"C:\Users\A & B's\service.stop",
        );
        assert!(script.starts_with('\u{feff}'));
        assert!(script.contains(r"-FilePath 'C:\Users\A & B''s\sace.exe'"));
        assert!(script.contains(r#""--data-dir" "C:\Users\A & B''s\.sace\data"'"#));
        assert!(script.contains(r"-RedirectStandardError 'C:\Users\A & B''s\stderr.log'"));
    }

    #[test]
    fn status_distinguishes_running_stopped_and_missing_services() {
        assert_eq!(
            linux::parse_status("LoadState=loaded\nActiveState=active\n"),
            Some("running")
        );
        assert_eq!(
            linux::parse_status("LoadState=loaded\nActiveState=inactive\n"),
            Some("stopped")
        );
        assert_eq!(
            linux::parse_status("LoadState=not-found\nActiveState=inactive\n"),
            Some("not installed")
        );
        assert_eq!(linux::parse_status("Failed to connect to bus"), None);
        assert_eq!(
            macos::parse_status("gui/501/com.sace.server = {\n\tstate = running\n}"),
            Some("running")
        );
        assert_eq!(
            macos::parse_status("\tstate = not running"),
            Some("stopped")
        );
        assert_eq!(macos::parse_status("Could not find service"), None);
    }
}
