//! Desktop notifications.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, action, exact_args, fail, manifest,
        proc::{Env, Spec},
        unknown_action,
    },
};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Reads `{title, body}` from standard input, so user text never becomes part of the script.
const TOAST: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
$note = [Console]::In.ReadToEnd() | ConvertFrom-Json
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$kind = [Windows.UI.Notifications.ToastTemplateType]::ToastText02
$xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent($kind)
$lines = $xml.GetElementsByTagName('text')
[void]$lines.Item(0).AppendChild($xml.CreateTextNode([string]$note.title))
[void]$lines.Item(1).AppendChild($xml.CreateTextNode([string]$note.body))
$app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show($toast)
"#;

pub struct Notify {
    env: Env,
    os: &'static str,
}

impl Notify {
    pub(crate) fn new(env: Env) -> Self {
        Self { env, os: std::env::consts::OS }
    }

    fn program(&self) -> Option<PathBuf> {
        match self.os {
            "macos" => self.env.which("/usr/bin/osascript"),
            "windows" => {
                let root = self.env.get("SystemRoot").unwrap_or(r"C:\Windows");
                self.env.which(&format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe"))
            }
            _ => self.env.which("notify-send"),
        }
    }

    fn command(&self, program: PathBuf, title: &str, body: &str) -> Spec {
        let spec = match self.os {
            "macos" => {
                let show = "display notification (item 2 of argv) with title (item 1 of argv)";
                Spec::new(program, &["-e", "on run argv", "-e", show, "-e", "end run", "--", title, body])
            }
            "windows" => Spec::new(program, &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", TOAST])
                .stdin(json!({"title": title, "body": body}).to_string()),
            _ => Spec::new(program, &["--app-name=crabwire", "--", title, body]),
        };
        // The desktop session is found through variables such as DBUS_SESSION_BUS_ADDRESS.
        spec.env(self.env.everything())
    }
}

#[async_trait::async_trait]
impl Capability for Notify {
    fn name(&self) -> &'static str {
        "notify"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        let reason = match self.os {
            "macos" => "Notifications need /usr/bin/osascript.",
            "windows" => "Notifications need Windows PowerShell.",
            _ => "Notifications need notify-send; install the libnotify-bin package.",
        };
        self.program().is_none().then(|| reason.into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        self.program()?;
        let show = action(
            "Show a notification on this computer.",
            json!({"title": {"type": "string", "maxLength": 80}, "body": {"type": "string", "maxLength": 500}}),
        );
        Some(manifest("1", "Notifications", "Show notifications on the desktop.", json!({"show": show}), &[]))
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        if action != "show" {
            return Err(unknown_action());
        }
        let map = exact_args(&args, &["title", "body"])?;
        let text = |key: &str, max: usize| {
            let value = map[key].as_str().filter(|t| t.chars().count() <= max && !t.contains('\0'));
            value.ok_or_else(|| fail(format!("Pass {key} as text of at most {max} characters.")))
        };
        let (title, body) = (text("title", 80)?, text("body", 500)?);
        let program = self.program().ok_or_else(|| fail("Notifications are not available on this computer."))?;
        match self.command(program, title, body).run().await {
            Ok(out) if out.code == Some(0) => Ok(json!({"shown": true})),
            _ => Err(fail("The notification could not be shown.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;

    #[tokio::test]
    async fn text_is_passed_as_data() {
        let bed = Bed::new();
        let cap = |os| Notify { env: bed.env(&[]), os };
        let ctx = bed.ctx(Value::Null);
        let linux = cap("linux");
        assert!(linux.manifest(&ctx).await.is_none());
        assert!(linux.unavailable(&ctx).await.unwrap().contains("libnotify-bin"));
        bed.program("notify-send", "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/args\"\n");
        let args = json!({"title": "-x \"; rm -rf /", "body": "$(id) `id`"});
        assert_eq!(linux.invoke(&ctx, "show", args).await.unwrap(), json!({"shown": true}));
        assert_eq!(bed.read("args"), "--app-name=crabwire\n--\n-x \"; rm -rf /\n$(id) `id`\n");
        assert_eq!(linux.manifest(&ctx).await.unwrap()["title"], "Notifications");

        let mac = cap("macos").command("osascript".into(), "-e", "b");
        assert_eq!(mac.args[6..], ["--", "-e", "b"]);
        let windows = cap("windows").command("powershell".into(), "'; exit", "b");
        assert!(windows.args.iter().all(|a| !a.to_str().unwrap().contains("exit")));
        assert_eq!(windows.stdin.unwrap(), br#"{"title":"'; exit","body":"b"}"#);
    }

    #[tokio::test]
    async fn arguments_are_checked() {
        let bed = Bed::new();
        bed.program("notify-send", "#!/bin/sh\nexit 1\n");
        let cap = Notify { env: bed.env(&[]), os: "linux" };
        let ctx = bed.ctx(Value::Null);
        for bad in [
            json!({"title": "t"}),
            json!({"title": "t".repeat(81), "body": ""}),
            json!({"title": "t", "body": "b".repeat(501)}),
            json!({"title": "t", "body": "\u{0}"}),
            json!({"title": "t", "body": 1}),
            json!({"title": "t", "body": "", "x": 1}),
        ] {
            assert!(cap.invoke(&ctx, "show", bad).await.is_err());
        }
        let failed = cap.invoke(&ctx, "show", json!({"title": "t", "body": "b"})).await.unwrap_err();
        assert_eq!(failed.message, "The notification could not be shown.");
        assert!(cap.invoke(&ctx, "hide", json!({})).await.is_err());
    }
}
