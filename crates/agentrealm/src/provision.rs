//! `install`, `upgrade` and `status` (DESIGN §8.5): one reconcile engine.

use std::{io::IsTerminal, io::Write, path::PathBuf, sync::Arc};

use anyhow::{Context, bail};
use realm_core::RealmConfig;
use realm_provision::{
    Answers, Class, NodeState, Plan, Provisioner, RealmManifest, generate::ServersFile,
};
use realm_store::{PgRealmStore, RealmStore};

pub enum Mode {
    Install,
    Upgrade { plan_only: bool },
}

pub struct Options {
    pub answers: Option<PathBuf>,
    pub yes: bool,
    /// Ask for every input again, offering the current values.
    pub reconfigure: bool,
}

fn provisioner(config: &RealmConfig) -> anyhow::Result<Provisioner> {
    Ok(Provisioner::new(
        NodeState::new(config.state_dir()),
        config.providers.ollama_url.clone(),
    )?)
}

async fn manifest(config: &RealmConfig, realm: &str) -> anyhow::Result<RealmManifest> {
    if !config.realms.iter().any(|r| r == realm) {
        bail!(
            "realm `{realm}` is not hosted by this node (realms = {:?}); add it to the config first",
            config.realms
        );
    }
    let store: Arc<dyn RealmStore> = Arc::new(
        PgRealmStore::connect(&config.database.url, config.database.max_connections).await?,
    );
    let servers = match &config.mcp_servers_file {
        Some(path) => Some(ServersFile::load(path)?),
        None => None,
    };
    Ok(realm_provision::generate::generate(store.as_ref(), realm, servers.as_ref()).await?)
}

fn print_plan(m: &RealmManifest, plan: &Plan) {
    println!(
        "Realm {} · manifest {}",
        m.realm,
        short(&plan.manifest_hash)
    );
    match &plan.lock_hash {
        None => println!("  not installed on this node yet"),
        Some(h) if h == &plan.manifest_hash => println!("  installed; requirements unchanged"),
        Some(h) => println!("  installed from {}; requirements changed since", short(h)),
    }
    for w in &m.warnings {
        println!("  ! {w}");
    }
    for class in [
        Class::Blocking,
        Class::NeedsInput,
        Class::Automatic,
        Class::Removal,
        Class::Satisfied,
    ] {
        let items: Vec<_> = plan.of(class).collect();
        if items.is_empty() {
            continue;
        }
        println!("  {}:", class.label());
        for i in items {
            println!("    - {}", i.summary);
        }
    }
}

fn short(hash: &str) -> &str {
    let h = hash.strip_prefix("sha256:").unwrap_or(hash);
    &h[..h.len().min(12)]
}

fn confirm(prompt: &str) -> anyhow::Result<bool> {
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(matches!(s.trim(), "y" | "Y" | "yes"))
}

pub async fn reconcile(
    config: &RealmConfig,
    realm: &str,
    mode: Mode,
    opts: Options,
) -> anyhow::Result<()> {
    let m = manifest(config, realm).await?;
    let p = provisioner(config)?;
    let (plan, lock) = p.plan(&m).await?;
    print_plan(&m, &plan);

    match (&mode, &lock) {
        (Mode::Upgrade { plan_only: true }, _) => return Ok(()),
        (Mode::Install, Some(_)) => println!("\nAlready installed; continuing as an upgrade."),
        (Mode::Upgrade { .. }, None) => println!("\nNot installed yet; continuing as an install."),
        _ => {}
    }
    if plan.has(Class::Blocking) {
        bail!("cannot proceed until the blocking items above are resolved");
    }
    let mut answers = match &opts.answers {
        Some(path) => {
            Answers::from_file(path).with_context(|| format!("reading {}", path.display()))?
        }
        None => Answers::default(),
    };
    let interactive = std::io::stdin().is_terminal();
    let defaults = p.defaults(&m, lock.as_ref());
    if opts.reconfigure {
        if !interactive {
            bail!("--reconfigure asks for each input, so it needs a terminal (or use --answers)");
        }
        println!("\nReconfigure (Enter keeps the value shown):");
        answers.gather_reconfigure(&m, &defaults)?;
    }
    // Explicit answers are always applied, e.g. to correct a mount path or an
    // endpoint on an otherwise satisfied realm.
    if plan.is_satisfied() && answers.is_empty() {
        println!("\nNothing to do.");
        return verify(&p, &m).await;
    }

    if plan.has(Class::NeedsInput) && interactive {
        println!("\nInputs needed (Enter accepts the value in brackets):");
        answers.gather_interactively(&plan, &defaults)?;
    }
    // Headless runs take the default for any mount still unanswered.
    answers.fill_mount_defaults(&plan, &defaults);
    // Every apply writes node state (secrets, lock, mounts): confirm, or
    // require --yes when there's no terminal to ask.
    if !opts.yes {
        if !interactive {
            bail!("refusing to apply non-interactively without --yes");
        }
        if !confirm("\nApply the plan above?")? {
            bail!("aborted");
        }
    }

    let mut progress = |msg: String| println!("  {msg}");
    let lock = p.apply(&m, &plan, &answers, &mut progress).await?;
    println!(
        "\nApplied {} (lock: {})",
        short(&lock.manifest_hash),
        p.state()
            .dir()
            .join("realms")
            .join(&m.realm)
            .join("lock.json")
            .display()
    );
    if !lock.mounts.is_empty() {
        println!(
            "Mounts are in {}; use it with `docker compose -f docker-compose.yml -f <that file> up -d`.",
            p.state().dir().join("compose.override.yml").display()
        );
    }
    verify(&p, &m).await
}

async fn verify(p: &Provisioner, m: &RealmManifest) -> anyhow::Result<()> {
    let Some(lock) = p.state().load_lock(&m.realm)? else {
        return Ok(());
    };
    println!("\nVerify:");
    let checks = p.verify(m, &lock).await?;
    for c in &checks {
        println!("  [{}] {}", if c.ok { "ok" } else { "!!" }, c.summary);
    }
    let failed = checks.iter().filter(|c| !c.ok).count();
    if failed > 0 {
        bail!(
            "{failed} verification check(s) failed; to change inputs run \
             `agentrealm upgrade {} --reconfigure` (or pass --answers)",
            m.realm
        );
    }
    Ok(())
}

/// Provisioning state of each hosted realm (or one).
pub async fn status(config: &RealmConfig, realm: Option<String>) -> anyhow::Result<()> {
    let realms = match realm {
        Some(r) => vec![r],
        None => config.realms.clone(),
    };
    let p = provisioner(config)?;
    for r in realms {
        let m = manifest(config, &r).await?;
        let (plan, _) = p.plan(&m).await?;
        let state = if plan.lock_hash.is_none() {
            "not installed: run `agentrealm install`"
        } else if plan.has(Class::Blocking) {
            "blocked: see `agentrealm upgrade --plan`"
        } else if plan.has(Class::NeedsInput) {
            "degraded: requirements need input (`agentrealm upgrade`)"
        } else if plan.drifted() || plan.has(Class::Automatic) || plan.has(Class::Removal) {
            "upgrade available (`agentrealm upgrade --plan`)"
        } else {
            // An unchanged lock is not evidence of health: check the applied
            // state (mounts, endpoints, models, secrets) too.
            let failed: Vec<String> = match p.state().load_lock(&r)? {
                Some(lock) => p
                    .verify(&m, &lock)
                    .await?
                    .into_iter()
                    .filter(|c| !c.ok)
                    .map(|c| c.summary)
                    .collect(),
                None => vec![],
            };
            if failed.is_empty() {
                "up to date"
            } else {
                println!(
                    "{r}: degraded: verification failed (fix: agentrealm upgrade {r} --reconfigure):"
                );
                for f in failed {
                    println!("  - {f}");
                }
                continue;
            }
        };
        println!("{r}: {state}");
    }
    Ok(())
}
