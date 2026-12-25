//! The running instance. Every module gets `&SharedApp` and keeps its in-memory state in its own field here.

use crate::{Error, Result};
use crate::{
    blocks, blocks::Block, bus::Bus, companion_server, config::Config, core, http, mcp, net::Net, seal::Sealer,
    store::Store,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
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
    /// Found while starting, besides those of the configuration.
    problems: Mutex<Vec<String>>,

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
        crate::util::restrict_dir(&dir)?;
        crate::cli::backup::before_open(&cfg)?;
        let conn = Store::connect(&private_file(&dir.join(crate::config::DATABASE))?)?;
        core::status::check_version(&conn)?;
        let store = Store::migrate(conn)?;
        let cfg = cfg.with_stored_blocks(&store)?;
        let sealer = Sealer::load_or_create(&dir.join("claim-key"))?;
        let file_sealer = Sealer::load_or_create(&dir.join("files-key"))?;
        core::status::opened(&store, &sealer)?;
        Self::assemble(cfg, store, sealer, file_sealer, BTreeMap::new())
    }

    /// An instance that leaves no files, for commands that look at one that never ran.
    pub fn in_memory(cfg: Config) -> Result<SharedApp> {
        let key = crate::util::random_bytes::<32>();
        Self::assemble(cfg, Store::memory()?, Sealer::from_key(&key), Sealer::from_key(&key), BTreeMap::new())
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

    /// As `for_tests`, without any block, so that no block type has to accept the settings.
    #[cfg(test)]
    pub fn without_blocks(cfg: Config) -> SharedApp {
        Self::with_only(cfg, BTreeMap::new())
    }

    /// As `for_tests`, with these blocks in place of the configured ones.
    #[cfg(test)]
    pub fn with_only(cfg: Config, blocks: BTreeMap<String, Arc<dyn Block>>) -> SharedApp {
        let key = crate::util::random_bytes::<32>();
        let store = Store::memory().unwrap();
        let app = Self::bare(cfg, store, Sealer::from_key(&key), Sealer::from_key(&key)).unwrap();
        let _ = app.blocks.set(blocks);
        Arc::new(app)
    }

    fn assemble(
        cfg: Config,
        store: Store,
        sealer: Sealer,
        file_sealer: Sealer,
        extra: BTreeMap<String, Arc<dyn Block>>,
    ) -> Result<SharedApp> {
        let app = Arc::new(Self::bare(cfg, store, sealer, file_sealer)?);
        let mut built = blocks::build(&app)?;
        built.extend(extra);
        let _ = app.blocks.set(built);
        Ok(app)
    }

    /// Everything but the blocks.
    fn bare(cfg: Config, store: Store, sealer: Sealer, file_sealer: Sealer) -> Result<Self> {
        Ok(Self {
            net: Net::new()?,
            bus: Bus::default(),
            started_at: crate::util::now(),
            blocks: OnceLock::new(),
            problems: Default::default(),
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
        })
    }

    /// Starts background work: module loops, then every block. What cannot start is left out and noted.
    pub async fn start(self: &Arc<Self>) {
        core::start(self);
        for (name, block) in self.blocks() {
            if let Err(e) = block.clone().start(self.clone()).await {
                tracing::error!(block = name, "start failed: {e}");
            }
        }
    }

    /// Notes something that keeps part of the instance from working, for the log and the status.
    pub fn add_problem(&self, text: String) {
        tracing::error!("{text}");
        self.problems.lock().unwrap_or_else(|e| e.into_inner()).push(text);
    }

    pub fn problems(&self) -> Vec<String> {
        [&self.cfg.problems[..], &self.problems.lock().unwrap_or_else(|e| e.into_inner())].concat()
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
    crate::util::private_file()
        .append(true)
        .create(true)
        .open(path)
        .map_err(|e| Error::conflict(format!("Cannot open {}: {e}.", path.display())))?;
    Ok(path.to_path_buf())
}
