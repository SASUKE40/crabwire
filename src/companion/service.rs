//! Background service definitions for launchd, systemd and Task Scheduler (section 13), shared with `crabwire service`.

use super::state;
use crate::{Error, Result, util};
use clap::Subcommand;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const LOG_TAIL: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum ServiceAction {
    /// Install the service and start it now and at every login
    Install,
    /// Start the installed service
    Start,
    /// Stop the service until the next login
    Stop,
    /// Show whether the service is installed and running
    Status,
    /// Print the latest log lines
    Logs,
    /// Remove the service; settings and data stay
    Uninstall,
}

/// What to run, independent of the platform.
pub struct Spec {
    /// systemd unit, launchd label suffix and task name.
    pub name: String,
    pub description: String,
    pub args: Vec<String>,
    /// Holds the task definition and the log on Windows.
    pub files: PathBuf,
    /// Names used by older versions.
    pub legacy: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Manager {
    Systemd,
    Launchd,
    TaskScheduler,
}

pub struct Service {
    spec: Spec,
    manager: Manager,
    program: PathBuf,
    /// Absolute entries of the installing shell's `PATH`.
    path: String,
    /// Folder of the definition.
    units: PathBuf,
    /// Command that controls the service manager.
    tool: PathBuf,
}

/// First 16 hex digits of the SHA-256 of a directory path; tells services of different directories apart.
pub fn dir_suffix(dir: &Path) -> String {
    util::sha256_hex(dir.to_string_lossy().as_bytes())[..16].to_string()
}

/// `crabwire companion service ...`.
pub async fn companion(dir: &Path, action: ServiceAction) -> Result<i32> {
    let suffix = if dir == state::standard_dir() { String::new() } else { format!("-{}", dir_suffix(dir)) };
    let service = Service::new(Spec {
        name: format!("crabwire-companion{suffix}"),
        description: "crabwire companion".into(),
        args: vec!["companion".into(), "background".into(), dir.to_string_lossy().into_owned()],
        files: dir.into(),
        legacy: vec![format!("switchboard-companion{suffix}")],
    })?;
    if matches!(action, ServiceAction::Install | ServiceAction::Start) {
        if state::load(dir)?.is_none() {
            return Err(Error::not_found("this computer is not paired; run `crabwire companion connect URL` first"));
        }
        if state::is_running(dir) && !service.running().await {
            return Err(state::already_running());
        }
    }
    service.run(action).await
}

impl Service {
    pub fn new(spec: Spec) -> Result<Self> {
        let (manager, units, tool) = if cfg!(target_os = "macos") {
            (Manager::Launchd, state::home().join("Library/LaunchAgents"), "/bin/launchctl")
        } else if cfg!(windows) {
            (Manager::TaskScheduler, spec.files.clone(), "schtasks.exe")
        } else {
            (Manager::Systemd, state::xdg_config().join("systemd/user"), "systemctl")
        };
        let entries = std::env::var_os("PATH").unwrap_or_default();
        let entries = std::env::split_paths(&entries).filter(|p| p.is_absolute());
        let path = std::env::join_paths(entries).unwrap_or_default().to_string_lossy().into_owned();
        Ok(Self { spec, manager, program: std::env::current_exe()?, path, units, tool: tool.into() })
    }

    pub async fn run(&self, action: ServiceAction) -> Result<i32> {
        match action {
            ServiceAction::Install => {
                refuse_throwaway(&self.program)?;
                self.install().await?;
                println!("The service is installed and running.");
            }
            ServiceAction::Start => {
                if !self.installed().await {
                    return Err(Error::not_found("the service is not installed; run `install` first"));
                }
                self.start().await?;
                println!("The service is running.");
            }
            ServiceAction::Stop => {
                self.stop().await?;
                println!("The service is stopped.");
            }
            ServiceAction::Status => {
                println!("{}", if self.installed().await { "installed" } else { "absent" });
                println!("{}", if self.running().await { "running" } else { "stopped" });
            }
            ServiceAction::Logs => print!("{}", self.logs().await?),
            ServiceAction::Uninstall => {
                self.uninstall().await?;
                println!("The service is removed.");
            }
        }
        Ok(0)
    }

    /// An unchanged definition is neither rewritten nor restarted.
    async fn install(&self) -> Result<()> {
        for old in &self.spec.legacy {
            self.remove(old).await?;
        }
        let (file, definition) = (self.file(&self.spec.name), self.definition().await?);
        if fs::read(&file).is_ok_and(|old| old == definition) && self.installed().await {
            return if self.running().await { Ok(()) } else { self.start().await };
        }
        fs::create_dir_all(&self.units)?;
        if self.manager != Manager::Systemd {
            self.prepare_log()?;
        }
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        state::write_atomic(&self.units, &name, &definition)?;
        match self.manager {
            Manager::Systemd => {
                self.tool(&["--user", "daemon-reload"]).await?;
                self.tool(&["--user", "enable", &self.spec.name]).await?;
                self.tool(&["--user", "restart", &self.spec.name]).await
            }
            Manager::Launchd => {
                let _ = self.stop().await;
                self.start().await
            }
            Manager::TaskScheduler => {
                let _ = self.stop().await;
                self.tool(&["/Create", "/F", "/TN", &self.task().await?, "/XML", &file.to_string_lossy()]).await?;
                self.start().await
            }
        }
    }

    async fn start(&self) -> Result<()> {
        match self.manager {
            Manager::Systemd => self.tool(&["--user", "start", &self.spec.name]).await,
            Manager::Launchd => {
                if self.call(&["print", &self.target(&self.spec.name)]).await?.status.success() {
                    return self.tool(&["kickstart", &self.target(&self.spec.name)]).await;
                }
                let file = self.file(&self.spec.name);
                // launchd refuses for a moment while the old instance is still going away.
                for _ in 0..10 {
                    if self.call(&["bootstrap", &domain(), &file.to_string_lossy()]).await?.status.success() {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(tool_failed("launchctl"))
            }
            Manager::TaskScheduler => self.tool(&["/Run", "/TN", &self.task().await?]).await,
        }
    }

    async fn stop(&self) -> Result<()> {
        if !self.running().await {
            return Ok(());
        }
        match self.manager {
            Manager::Systemd => self.tool(&["--user", "stop", &self.spec.name]).await,
            Manager::Launchd => self.tool(&["bootout", &self.target(&self.spec.name)]).await,
            Manager::TaskScheduler => self.tool(&["/End", "/TN", &self.task().await?]).await,
        }
    }

    async fn uninstall(&self) -> Result<()> {
        self.remove(&self.spec.name).await?;
        for old in &self.spec.legacy {
            self.remove(old).await?;
        }
        Ok(())
    }

    /// Stops and deletes a definition; does nothing when there is none.
    async fn remove(&self, name: &str) -> Result<()> {
        let file = self.file(name);
        match self.manager {
            Manager::Systemd if file.exists() => {
                self.tool(&["--user", "disable", "--now", name]).await?;
                fs::remove_file(&file)?;
                self.tool(&["--user", "daemon-reload"]).await
            }
            Manager::Launchd if file.exists() => {
                self.call(&["bootout", &self.target(name)]).await?;
                Ok(fs::remove_file(&file)?)
            }
            // Older versions never registered a task under another name.
            Manager::TaskScheduler if name == self.spec.name && self.installed().await => {
                let task = self.task().await?;
                self.call(&["/End", "/TN", &task]).await?;
                self.tool(&["/Delete", "/F", "/TN", &task]).await?;
                let _ = fs::remove_file(&file);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn installed(&self) -> bool {
        let Ok(task) = self.task().await else { return false };
        self.manager != Manager::TaskScheduler && self.file(&self.spec.name).exists()
            || self.manager == Manager::TaskScheduler && self.succeeds(&["/Query", "/TN", &task]).await
    }

    async fn running(&self) -> bool {
        match self.manager {
            Manager::Systemd => self.succeeds(&["--user", "is-active", "--quiet", &self.spec.name]).await,
            Manager::Launchd => self
                .call(&["print", &self.target(&self.spec.name)])
                .await
                .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("state = running")),
            Manager::TaskScheduler => {
                // schtasks translates its status words; the object model does not.
                let Ok(task) = self.task().await else { return false };
                let script = format!("(Get-ScheduledTask -TaskName '{task}' -ErrorAction Stop).State");
                call(Path::new("powershell.exe"), &["-NoProfile", "-NonInteractive", "-Command", &script])
                    .await
                    .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "Running")
            }
        }
    }

    async fn logs(&self) -> Result<String> {
        if self.manager == Manager::Systemd {
            let args = ["--user", "--unit", &self.spec.name, "--lines", "100", "--no-pager"];
            let out = call(Path::new("journalctl"), &args).await?;
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let Ok(mut file) = fs::File::open(self.log()) else { return Ok(String::new()) };
        let skip = file.metadata()?.len().saturating_sub(LOG_TAIL);
        file.seek(SeekFrom::Start(skip))?;
        let mut bytes = vec![];
        file.take(LOG_TAIL).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn file(&self, name: &str) -> PathBuf {
        self.units.join(match self.manager {
            Manager::Systemd => format!("{name}.service"),
            Manager::Launchd => format!("{}.plist", label(name)),
            Manager::TaskScheduler => format!("{}-task.xml", self.short_name()),
        })
    }

    fn log(&self) -> PathBuf {
        match self.manager {
            Manager::Launchd => state::home().join("Library/Logs/crabwire").join(format!("{}.log", self.spec.name)),
            _ => self.spec.files.join(format!("{}.log", self.short_name())),
        }
    }

    /// `crabwire-companion-<hash>` is `companion`: the folder already tells instances apart.
    fn short_name(&self) -> &str {
        self.spec.name.split('-').nth(1).unwrap_or("service")
    }

    fn prepare_log(&self) -> Result<()> {
        let log = self.log();
        if let Some(dir) = log.parent() {
            state::ensure_private_dir(dir)?;
        }
        let mut options = fs::OpenOptions::new();
        state::private_mode(state::no_follow(options.append(true).create(true))).open(log)?;
        Ok(())
    }

    fn target(&self, name: &str) -> String {
        format!("{}/{}", domain(), label(name))
    }

    /// Task names are global on Windows, so they carry the user's SID.
    async fn task(&self) -> Result<String> {
        if self.manager != Manager::TaskScheduler {
            return Ok(self.spec.name.clone());
        }
        Ok(format!("{}-{}", self.spec.name, user_sid().await?))
    }

    async fn definition(&self) -> Result<Vec<u8>> {
        Ok(match self.manager {
            Manager::Systemd => self.unit()?.into_bytes(),
            Manager::Launchd => self.plist().into_bytes(),
            Manager::TaskScheduler => {
                let xml = self.task_xml(&user_sid().await?)?;
                [vec![0xff, 0xfe], xml.encode_utf16().flat_map(u16::to_le_bytes).collect()].concat()
            }
        })
    }

    fn unit(&self) -> Result<String> {
        let program = self.program.to_string_lossy();
        let words: Vec<&str> = std::iter::once(&*program).chain(self.spec.args.iter().map(String::as_str)).collect();
        if words.iter().any(|w| w.contains(['\n', '\r'])) || self.path.contains(['\n', '\r']) {
            return Err(Error::new(422, "invalid_path", "a path with a line break cannot be used in a service"));
        }
        let command: Vec<String> = words.iter().map(|w| systemd_quote(w).replace('$', "$$")).collect();
        Ok(format!(
            "[Unit]\nDescription={}\nStartLimitIntervalSec=0\n\n[Service]\nType=simple\nExecStart={}\nEnvironment={}\n\
             Restart=on-failure\nRestartSec=5\nUMask=0077\n\n[Install]\nWantedBy=default.target\n",
            self.spec.description,
            command.join(" "),
            systemd_quote(&format!("PATH={}", self.path)),
        ))
    }

    fn plist(&self) -> String {
        let program = self.program.to_string_lossy();
        let words = std::iter::once(&*program).chain(self.spec.args.iter().map(String::as_str));
        let args: String = words.map(|w| format!("    <string>{}</string>\n", xml(w))).collect();
        let log = xml(&self.log().to_string_lossy());
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{path}</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>Umask</key><integer>63</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            label = xml(&label(&self.spec.name)),
            path = xml(&self.path),
        )
    }

    fn task_xml(&self, sid: &str) -> Result<String> {
        let program = self.program.to_string_lossy();
        let words: Vec<&str> = std::iter::once(&*program).chain(self.spec.args.iter().map(String::as_str)).collect();
        let log = self.log().to_string_lossy().into_owned();
        // cmd.exe is only there to send the output to a file; it would expand these characters.
        if words.iter().copied().chain([log.as_str()]).any(|w| w.contains(['"', '%', '\n', '\r'])) {
            return Err(Error::new(
                422,
                "invalid_path",
                "move crabwire to a folder whose path has no quote or percent sign",
            ));
        }
        let quoted: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
        let path: Vec<&str> = self.path.split(';').filter(|p| !p.contains(['"', '%'])).collect();
        let command = format!("/d /s /c \"set \"PATH={}\"&& {} >> \"{log}\" 2>&1\"", path.join(";"), quoted.join(" "));
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>{description}</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
    <Hidden>true</Hidden>
  </Settings>
  <Actions Context="Author"><Exec><Command>%SystemRoot%\System32\cmd.exe</Command><Arguments>{arguments}</Arguments></Exec></Actions>
</Task>
"#,
            description = xml(&self.spec.description),
            sid = xml(sid),
            arguments = xml(&command),
        ))
    }

    async fn call(&self, args: &[&str]) -> Result<Output> {
        call(&self.tool, args).await
    }

    async fn succeeds(&self, args: &[&str]) -> bool {
        self.call(args).await.is_ok_and(|out| out.status.success())
    }

    async fn tool(&self, args: &[&str]) -> Result<()> {
        let out = self.call(args).await?;
        if out.status.success() {
            return Ok(());
        }
        Err(tool_failed(&self.tool.file_name().unwrap_or_default().to_string_lossy()))
    }
}

fn tool_failed(tool: &str) -> Error {
    Error::upstream(format!(
        "{tool} could not change the service; check that you are logged in to a normal user session"
    ))
}

async fn call(program: &Path, args: &[&str]) -> Result<Output> {
    let name = program.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut command = tokio::process::Command::new(program);
    command.args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(TOOL_TIMEOUT, command.output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(_)) => {
            Err(Error::upstream(format!("cannot run {name}; this computer has no supported service manager")))
        }
        Err(_) => Err(Error::upstream(format!("{name} did not answer"))),
    }
}

async fn user_sid() -> Result<String> {
    let out = call(Path::new("whoami.exe"), &["/user", "/fo", "csv", "/nh"]).await?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let sid = text.trim().rsplit(',').next().unwrap_or_default().trim_matches('"').to_string();
    let valid = sid.starts_with("S-1-") && sid.bytes().all(|b| b.is_ascii_digit() || b"S-".contains(&b));
    if valid { Ok(sid) } else { Err(Error::upstream("cannot find the current user's identifier")) }
}

fn label(name: &str) -> String {
    format!("io.github.sasuke40.{name}")
}

fn domain() -> String {
    #[cfg(unix)]
    return format!("gui/{}", state::uid());
    #[cfg(not(unix))]
    "gui".into()
}

fn systemd_quote(word: &str) -> String {
    format!("\"{}\"", word.replace('\\', r"\\").replace('"', "\\\"").replace('%', "%%"))
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A service must not point at a program that a package runner or the system deletes later.
fn refuse_throwaway(program: &Path) -> Result<()> {
    let cached = |part: &std::ffi::OsStr| [".cache", "Caches", "_npx"].iter().any(|name| part == *name);
    if program.starts_with(std::env::temp_dir()) || program.iter().any(cached) {
        return Err(Error::new(
            422,
            "temporary_install",
            "this copy of crabwire is in a temporary folder; install it permanently first, then install the service",
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn service(root: &Path, manager: Manager) -> Service {
        let tool = root.join("systemctl");
        let script = "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls\"\n\
                      case \"$*\" in *is-active*) test -e \"$(dirname \"$0\")/active\";; *restart*|*start*) touch \"$(dirname \"$0\")/active\";;\n\
                      *disable*|*stop*) rm -f \"$(dirname \"$0\")/active\";; esac\n";
        fs::write(&tool, script).unwrap();
        state::set_mode(&tool, 0o755).unwrap();
        Service {
            spec: Spec {
                name: "crabwire-companion".into(),
                description: "crabwire companion".into(),
                args: vec!["companion".into(), "background".into(), "/home/me/50% \"$x\"".into()],
                files: root.into(),
                legacy: vec!["switchboard-companion".into()],
            },
            manager,
            program: "/opt/crab wire/crabwire".into(),
            path: "/usr/bin:/opt/a&b".into(),
            units: root.join("units"),
            tool,
        }
    }

    fn calls(root: &Path) -> Vec<String> {
        let text = fs::read_to_string(root.join("calls")).unwrap_or_default();
        let _ = fs::remove_file(root.join("calls"));
        text.lines().filter(|l| !l.contains("is-active")).map(|l| l.trim_start_matches("--user ").to_string()).collect()
    }

    #[tokio::test]
    async fn systemd_install_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let mut service = service(root.path(), Manager::Systemd);
        let legacy = root.path().join("units/switchboard-companion.service");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "old").unwrap();

        service.install().await.unwrap();
        assert!(!legacy.exists());
        let want = [
            "disable --now switchboard-companion",
            "daemon-reload",
            "daemon-reload",
            "enable crabwire-companion",
            "restart crabwire-companion",
        ];
        assert_eq!(calls(root.path()), want);
        assert!(service.installed().await && service.running().await);

        service.install().await.unwrap();
        assert!(calls(root.path()).is_empty(), "nothing changed, nothing restarts");

        service.stop().await.unwrap();
        service.install().await.unwrap();
        assert_eq!(calls(root.path()), ["stop crabwire-companion", "start crabwire-companion"]);

        service.path = "/usr/bin".into();
        service.install().await.unwrap();
        assert_eq!(calls(root.path()).last().unwrap(), "restart crabwire-companion");

        service.uninstall().await.unwrap();
        assert!(!service.installed().await);
        calls(root.path());
        service.uninstall().await.unwrap();
        assert!(calls(root.path()).is_empty());
    }

    #[test]
    fn definitions_quote_every_value() {
        let root = tempfile::tempdir().unwrap();
        let unit = service(root.path(), Manager::Systemd).unit().unwrap();
        assert!(
            unit.contains(r#"ExecStart="/opt/crab wire/crabwire" "companion" "background" "/home/me/50%% \"$$x\"""#),
            "{unit}"
        );
        for line in ["Restart=on-failure", "RestartSec=5", "UMask=0077", "WantedBy=default.target"] {
            assert!(unit.contains(line));
        }
        let plist = service(root.path(), Manager::Launchd).plist();
        assert!(plist.contains("<string>io.github.sasuke40.crabwire-companion</string>"));
        assert!(plist.contains("<string>/usr/bin:/opt/a&amp;b</string>"));
        assert!(plist.contains("<string>/home/me/50% &quot;$x&quot;</string>"));

        let mut task = service(root.path(), Manager::TaskScheduler);
        assert!(task.task_xml("S-1-5-21-1").is_err(), "cmd.exe would expand the percent sign");
        task.spec.args[2] = r"C:\Users\me\AppData\Roaming\crabwire".into();
        let xml = task.task_xml("S-1-5-21-1").unwrap();
        assert!(xml.contains("LeastPrivilege") && xml.contains("PT0S") && xml.contains("IgnoreNew"));
    }

    #[test]
    fn temporary_copies_are_refused() {
        assert!(refuse_throwaway(&std::env::temp_dir().join("x/crabwire")).is_err());
        assert!(refuse_throwaway(Path::new("/home/me/.cache/uv/archive/bin/crabwire")).is_err());
        assert!(refuse_throwaway(Path::new("/usr/local/bin/crabwire")).is_ok());
    }
}
