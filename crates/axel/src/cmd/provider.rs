//! `axel provider`: who serves each harness's model calls on this machine,
//! and the provider key that implies (ADR 0018).
//!
//! The Nous key lives in the keychain (`axel`/`nous`), or for a machine
//! without one in `AXEL_NOUS_API_KEY`. It is read by the session host, kept
//! in its memory only, and sent nowhere but Nous: the harness never sees it.

use std::io::{BufRead, IsTerminal, Read};

use anyhow::{Context, Result, bail};
use axel_i18n::t;
use axel_proxy::NousKey;
use axel_store::{Harness, Provider};

use crate::cli::ProviderCommand;

/// Keychain service and account of the Nous key: Axel's own item, so a
/// `NOUS_API_KEY` another tool exports never bills an agent by accident.
const KEYCHAIN_SERVICE: &str = "axel";
const KEYCHAIN_ACCOUNT: &str = "nous";

/// The environment variable that holds the Nous key where there is no
/// keychain.  The session host reads it, then removes it from its own
/// environment before starting anything, so no harness inherits it.
pub const NOUS_KEY_ENV: &str = "AXEL_NOUS_API_KEY";

/// Longest line read as a key from stdin: far past a 40-byte key, so a file
/// piped by mistake is refused rather than read whole.
const KEY_LINE_BYTES_MAX: u64 = 1024;

/// The harnesses `axel provider` lists: the ones a provider other than
/// their own can serve.
const LISTED: [Harness; 3] = [Harness::Claude, Harness::Codex, Harness::Antigravity];

pub fn run(ctx: &super::Ctx, command: Option<ProviderCommand>) -> Result<()> {
    match command {
        None | Some(ProviderCommand::Status) => status(ctx),
        Some(ProviderCommand::Use { harness, provider }) => use_provider(ctx, &harness, &provider),
        Some(ProviderCommand::Key { provider, remove }) => key(&provider, remove),
    }
}

/// The Nous key, if this machine has one; an unreadable keychain is an error,
/// never "no key", so a session meant for Nous can't quietly go elsewhere.
pub fn nous_key() -> Result<Option<NousKey>> {
    if let Ok(key) = std::env::var(NOUS_KEY_ENV)
        && !key.trim().is_empty()
    {
        return NousKey::new(&key).map(Some).with_context(|| t!("{name} does not hold a usable key", name = NOUS_KEY_ENV));
    }
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).context(t!("could not open the keychain"))?;
    match entry.get_password() {
        Ok(key) => NousKey::new(&key).map(Some).context(t!("the keychain's Nous key is not usable; set it again with `axel provider key nous`")),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error).context(t!("could not read the Nous key from the keychain")),
    }
}

fn status(ctx: &super::Ctx) -> Result<()> {
    for harness in LISTED {
        let provider = ctx.store.harness_provider(&harness)?;
        println!("{:<12} {}", harness.as_str(), provider);
    }
    let has_key = nous_key().map(|key| key.is_some());
    let key_line = match has_key {
        Ok(true) => t!("Nous key: set").to_string(),
        Ok(false) => t!("Nous key: not set (axel provider key nous)").to_string(),
        Err(error) => t!("Nous key: unreadable ({error})", error = format!("{error:#}")),
    };
    println!("{key_line}");
    Ok(())
}

fn use_provider(ctx: &super::Ctx, harness: &str, provider: &str) -> Result<()> {
    let harness = Harness::parse(harness);
    let Some(provider) = Provider::parse(provider) else {
        bail!("{}", t!("unknown provider {provider}: native or nous", provider = provider));
    };
    if !provider.serves(&harness) {
        bail!("{}", t!("{provider} does not serve {harness}", provider = provider, harness = harness));
    }
    if provider == Provider::Nous && nous_key()?.is_none() {
        bail!("{}", t!("no Nous key on this machine yet: axel provider key nous"));
    }
    ctx.store.set_harness_provider(&harness, provider)?;
    println!("{}", t!("{harness} runs on {provider} from its next session", harness = harness, provider = provider));
    Ok(())
}

fn key(provider: &str, remove: bool) -> Result<()> {
    if Provider::parse(provider) != Some(Provider::Nous) {
        bail!("{}", t!("only Nous takes a key"));
    }
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).context(t!("could not open the keychain"))?;
    if remove {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => println!("{}", t!("Nous key removed")),
            Err(error) => return Err(error).context(t!("could not remove the Nous key")),
        }
        return Ok(());
    }
    let typed = read_key()?;
    // Checked before it is stored: a key that can't go in a header never would.
    let checked = NousKey::new(&typed)?;
    drop(checked);
    entry.set_password(typed.trim()).context(t!("could not store the Nous key in the keychain"))?;
    println!("{}", t!("Nous key stored in the keychain"));
    Ok(())
}

/// The key, typed without echo on a terminal, else one line of stdin.
fn read_key() -> Result<String> {
    if std::io::stdin().is_terminal() {
        return Ok(dialoguer::Password::new().with_prompt(t!("Nous key")).interact()?);
    }
    let mut line = String::new();
    std::io::stdin().lock().take(KEY_LINE_BYTES_MAX).read_line(&mut line)?;
    if !line.ends_with('\n') && line.len() as u64 >= KEY_LINE_BYTES_MAX {
        bail!("{}", t!("the key on stdin is longer than {max} bytes", max = KEY_LINE_BYTES_MAX));
    }
    Ok(line)
}
