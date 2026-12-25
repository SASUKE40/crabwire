//! Automatic start of an instance (docs/spec/22-config-cli.md section 13).

use super::{Dir, ServiceCommand, server};
use crate::{
    Error, Result,
    companion::service::{Service, ServiceAction, Spec, dir_suffix},
};
use std::path::{Path, PathBuf};

pub async fn run(cmd: ServiceCommand) -> Result<i32> {
    let (action, dir, tunnel) = match cmd {
        ServiceCommand::Install { tunnel, dir } => (ServiceAction::Install, dir, tunnel),
        ServiceCommand::Start(dir) => (ServiceAction::Start, dir, None),
        ServiceCommand::Stop(dir) => (ServiceAction::Stop, dir, None),
        ServiceCommand::Status(dir) => (ServiceAction::Status, dir, None),
        ServiceCommand::Logs(dir) => (ServiceAction::Logs, dir, None),
        ServiceCommand::Uninstall(dir) => (ServiceAction::Uninstall, dir, None),
    };
    let path = instance_dir(&dir)?;
    // `up` prints a sign-in link only when it creates the instance. That link must not end up in the service log.
    if action == ServiceAction::Install && !exists(&path) {
        match server::init(Dir { dir: Some(path.clone()) }, None, false).await? {
            0 => {}
            code => return Ok(code),
        }
    }
    Service::new(spec(&path, tunnel))?.run(action).await
}

/// The same directory always gives the same service name, even after it was deleted.
fn instance_dir(dir: &Dir) -> Result<PathBuf> {
    let path = match &dir.dir {
        Some(dir) => std::path::absolute(dir),
        None => std::env::current_dir(),
    };
    let path = path.map_err(|_| Error::internal("cannot find the instance directory"))?;
    Ok(path.canonicalize().unwrap_or(path))
}

fn exists(dir: &Path) -> bool {
    dir.join("config/crabwire.yaml").exists() || dir.join("data/crabwire.db").exists()
}

fn spec(dir: &Path, tunnel: Option<String>) -> Spec {
    let mut args = vec!["up".to_string(), "--dir".into(), dir.to_string_lossy().into_owned()];
    args.extend(tunnel.into_iter().flat_map(|t| ["--tunnel".to_string(), t]));
    Spec {
        name: format!("crabwire-instance-{}", dir_suffix(dir)),
        description: "crabwire server".into(),
        args,
        files: dir.join("data"),
        legacy: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_service_per_directory() {
        let a = spec(Path::new("/srv/a"), Some("tailscale".into()));
        assert_eq!(a.args, ["up", "--dir", "/srv/a", "--tunnel", "tailscale"]);
        assert_eq!(a.name, format!("crabwire-instance-{}", &crate::util::sha256_hex("/srv/a")[..16]));
        assert_ne!(a.name, spec(Path::new("/srv/b"), None).name);
    }
}
