//! The running instance. Every module gets `&SharedApp` and keeps its in-memory state in its own field here.

use crate::{Error, Result};
use crate::{
    blocks, blocks::Block, bus::Bus, companion_server, config::Config, core, http, mcp, net::Net, seal::Sealer,
    store::Store,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

pub type SharedApp = Arc<App>;

pub struct App {
    pub cfg: Config,
    pub store: Store,
    /// Seals credentials (`claim-key` in the data directory).
    pub sealer: Sealer,
    /// Seals per-file keys (`files-key`).
    pub file_sealer: Sealer,
    pub net: Net,
    pub bus: Bus,
    pub started_at: f64,
    blocks: OnceLock<BTreeMap<String, Arc<dyn Block>>>,

    // Per-module in-memory state; each type lives in, and is owned by, its module.
    pub guard: http::guard::State,
    pub oauth: http::oauth::State,
    pub login: http::login::State,
    pub access: core::access::State,
    pub targets: core::targets::State,
    pub memory: core::memory::State,
    pub files: core::files::State,
    pub wakes: core::wakes::State,
    pub modes: core::modes::State,
    pub chat: core::chat::State,
    pub delivery: core::delivery::State,
    pub messaging: core::messaging::State,
    pub mcp: mcp::State,
    pub companion: companion_server::State,
}

impl App {
    /// Opens the data directory and builds every block. Starts no background work.
    pub fn new(cfg: Config) -> Result<SharedApp> {
        let dir = cfg.data_dir();
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let store = Store::open(&private_file(&dir.join(crate::config::DATABASE))?)?;
        let cfg = cfg.with_stored_blocks(&store)?;
        let sealer = Sealer::load_or_create(&key_file(&dir, "claim-key"))?;
        let file_sealer = Sealer::load_or_create(&key_file(&dir, "files-key"))?;
        core::status::opened(&store, &sealer, &dir)?;
        Self::assemble(cfg, store, sealer, file_sealer, BTreeMap::new())
    }

    /// In-memory instance for unit tests.
    pub fn for_tests(cfg: Config) -> SharedApp {
        Self::for_tests_with(cfg, BTreeMap::new())
    }

    /// In-memory instance for unit tests, with `extra` blocks added or replacing configured ones by name.
    pub fn for_tests_with(cfg: Config, extra: BTreeMap<String, Arc<dyn Block>>) -> SharedApp {
        let key = crate::util::random_bytes::<32>();
        Self::assemble(cfg, Store::memory().unwrap(), Sealer::from_key(&key), Sealer::from_key(&key), extra).unwrap()
    }

    fn assemble(
        cfg: Config,
        store: Store,
        sealer: Sealer,
        file_sealer: Sealer,
        extra: BTreeMap<String, Arc<dyn Block>>,
    ) -> Result<SharedApp> {
        let app = Arc::new(Self {
            net: Net::new()?,
            bus: Bus::default(),
            started_at: crate::util::now(),
            blocks: OnceLock::new(),
            guard: Default::default(),
            oauth: Default::default(),
            login: Default::default(),
            access: Default::default(),
            targets: Default::default(),
            memory: Default::default(),
            files: Default::default(),
            wakes: Default::default(),
            modes: Default::default(),
            chat: Default::default(),
            delivery: Default::default(),
            messaging: Default::default(),
            mcp: Default::default(),
            companion: Default::default(),
            cfg,
            store,
            sealer,
            file_sealer,
        });
        let mut built = blocks::build(&app)?;
        built.extend(extra);
        let _ = app.blocks.set(built);
        Ok(app)
    }

    /// Starts background work: module loops, then every block.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        core::start(self).await?;
        for (name, block) in self.blocks() {
            if let Err(e) = block.clone().start(self.clone()).await {
                tracing::error!(block = name, "start failed: {e}");
            }
        }
        Ok(())
    }

    /// Enabled blocks by config name, in name order. `cfg.blocks()` has config order.
    pub fn blocks(&self) -> &BTreeMap<String, Arc<dyn Block>> {
        static EMPTY: BTreeMap<String, Arc<dyn Block>> = BTreeMap::new();
        self.blocks.get().unwrap_or(&EMPTY)
    }

    pub fn block(&self, name: &str) -> Result<&Arc<dyn Block>> {
        self.blocks().get(name).ok_or_else(|| Error::not_found(format!("no block named '{name}'")))
    }
}

/// Creates the file with mode 0600 when it is missing; SQLite gives its side files the same mode.
fn private_file(path: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path)?;
    Ok(path.to_path_buf())
}

/// A key file of the original program can have another format. It is left alone and ours gets its own name.
fn key_file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let foreign = std::fs::metadata(&path).is_ok_and(|m| m.len() != 32);
    if foreign && core::status::original_database(dir).is_some() { dir.join(format!("crabwire-{name}")) } else { path }
}
