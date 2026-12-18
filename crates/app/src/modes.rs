//! Exactly one library, player and history profile per process. Changes use
//! normal shutdown, so a previous session cannot deliver events to the new one.
use crate::{AppWindow, ModeChange, Senders};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::oneshot;
use tonearm_core::Secret;
use tonearm_core::catalog::navidrome::{self, Client};
use tonearm_core::config::{Mode, NavidromeSettings, Settings};

static PROFILE: OnceLock<PathBuf> = OnceLock::new();
pub fn profile() -> PathBuf {
    PROFILE
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("music"))
}

fn selection(saved: Mode, args: impl Iterator<Item = std::ffi::OsString>) -> Mode {
    let mut files = false;
    for arg in args {
        if arg == "--spotify" {
            return Mode::Spotify;
        }
        if arg == "--free" {
            return Mode::Free;
        }
        if arg == "--navidrome" {
            return Mode::Navidrome;
        }
        files |= arg == "--play" || !arg.to_string_lossy().starts_with('-');
    }
    if files { Mode::Free } else { saved }
}

#[cfg(not(test))]
fn store() -> Arc<dyn tonearm_core::SecretStore> {
    tonearm_core::system_store()
}

#[cfg(test)]
pub(crate) fn store() -> Arc<dyn tonearm_core::SecretStore> {
    static STORE: OnceLock<Arc<tonearm_core::MemoryStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(tonearm_core::MemoryStore::default()))
        .clone()
}

fn saved_secret(cfg: &NavidromeSettings) -> Result<Secret, String> {
    store()
        .get(&navidrome::credential_id(cfg))
        .map_err(|_| "Не удалось открыть хранилище паролей")?
        .ok_or_else(|| "Введите пароль или API-ключ для этого сервера.".into())
}

pub struct Startup {
    pub mode: Mode,
    pub server: Option<Client>,
    error: Option<String>,
}

pub fn startup(s: &Settings) -> Startup {
    let mut mode = if cfg!(debug_assertions) && std::env::var_os("TONEARM_UI_PREVIEW").is_some() {
        Mode::Spotify
    } else if cfg!(test) {
        s.mode
    } else {
        selection(s.mode, std::env::args_os().skip(1))
    };
    let mut error = None;
    let mut server = None;
    if mode == Mode::Navidrome {
        if s.navidrome.url.is_empty() {
            error = Some(String::new());
        } else {
            match saved_secret(&s.navidrome).and_then(|secret| Client::new(&s.navidrome, secret)) {
                Ok(client) => server = Some(client),
                Err(message) => error = Some(message),
            }
        }
        if server.is_none() {
            mode = Mode::Free;
        }
    }
    let profile = match &server {
        Some(client) => PathBuf::from(client.history_id()),
        None if mode == Mode::Spotify => PathBuf::new(),
        None => PathBuf::from("music"),
    };
    let _ = PROFILE.set(profile);
    Startup {
        mode,
        server,
        error,
    }
}

struct VerifiedServer {
    config: NavidromeSettings,
    new_secret: Option<Secret>,
}

// Probing is read-only. Even a successful reply must go back through the UI
// before we can persist credentials or request a restart.
async fn validate(
    address: String,
    user: String,
    password: Secret,
) -> Result<VerifiedServer, String> {
    let cfg = navidrome::settings(&address, &user)?;
    let remember = !password.expose().is_empty();
    let secret = if remember {
        password
    } else {
        let c = cfg.clone();
        tokio::task::spawn_blocking(move || saved_secret(&c))
            .await
            .map_err(|_| "Не удалось прочитать данные входа")??
    };
    Client::new(&cfg, secret.clone())?.ping().await?;
    Ok(VerifiedServer {
        config: cfg,
        new_secret: remember.then_some(secret),
    })
}

fn save_mode(
    w: &AppWindow,
    s: &Senders,
    restart: Arc<AtomicBool>,
    mode: Mode,
    server: Option<VerifiedServer>,
) {
    w.set_mode_change(ModeChange::Saving);
    let weak = s.window.clone();
    let shared = s.settings.clone();
    s.rt.spawn_blocking(move || {
        let save = || -> Result<(), &'static str> {
            if let Some(VerifiedServer {
                config,
                new_secret: Some(secret),
            }) = &server
            {
                store()
                    .set(&navidrome::credential_id(config), secret)
                    .map_err(|_| "Не удалось сохранить данные входа")?;
            }
            let mut settings = shared.lock().map_err(|_| "Настройки недоступны")?;
            let mut next = settings.clone();
            next.mode = mode;
            if let Some(server) = server {
                next.navidrome = server.config;
            }
            tonearm_core::fsutil::flush();
            next.save()
                .map_err(|_| "Не удалось записать настройки Tonearm")?;
            *settings = next;
            Ok(())
        };
        let result = save();
        let _ = weak.upgrade_in_event_loop(move |w| match result {
            Ok(()) => {
                restart.store(true, Ordering::Release);
                if !cfg!(test) {
                    let _ = slint::quit_event_loop();
                }
            }
            Err(message) => {
                w.set_mode_error(message.into());
                w.set_mode_change(ModeChange::Idle);
            }
        });
    });
}

pub fn bind(w: &AppWindow, s: &Senders, start: &Startup, settings: &Settings) -> Arc<AtomicBool> {
    let current = match start.mode {
        Mode::Free => 0,
        Mode::Spotify => 1,
        Mode::Navidrome => 2,
    };
    w.set_mode_index(current);
    w.set_mode_persisted(settings.mode == start.mode);
    w.set_server_url(settings.navidrome.url.clone().into());
    w.set_server_user(settings.navidrome.username.clone().into());
    if let Some(message) = &start.error {
        w.set_mode_target(2);
        w.set_mode_error(message.clone().into());
        w.set_modes_open(true);
    }
    let restart = Arc::new(AtomicBool::new(false));
    // Dropping a check's receiver interrupts the request. An already queued
    // reply can also see it was cancelled, even if a new check has started.
    let pending = Rc::new(Cell::new(None));
    let check = pending.clone();
    let weak = s.window.clone();
    w.on_cancel_mode_check(move || {
        if let Some(w) = weak.upgrade()
            && w.get_mode_change() == ModeChange::Checking
        {
            check.take();
            w.set_mode_change(ModeChange::Idle);
        }
    });
    let flag = restart.clone();
    let senders = s.clone();
    w.on_switch_mode(move |target, address, user, credential| {
        let Some(w) = senders.window.upgrade() else {
            return;
        };
        if w.get_mode_busy() {
            return;
        }
        if std::env::var_os("TONEARM_UI_PREVIEW").is_some() {
            w.set_mode_error("Смена режима недоступна в демонстрации".into());
            return;
        }
        let mode = match target {
            0 => Mode::Free,
            1 => Mode::Spotify,
            2 => Mode::Navidrome,
            _ => return,
        };
        w.set_mode_error("".into());
        if mode != Mode::Navidrome {
            save_mode(&w, &senders, flag.clone(), mode, None);
            return;
        }

        w.set_mode_change(ModeChange::Checking);
        let (mut probe, cancel) = oneshot::channel::<()>();
        pending.set(Some(cancel));
        let addr = address.to_string();
        let name = user.to_string();
        let secret = Secret::new(credential.to_string());
        let s = senders.clone();
        let flag = flag.clone();
        senders.rt.spawn(async move {
            let result = tokio::select! {
                _ = probe.closed() => return,
                res = tokio::time::timeout(Duration::from_secs(15), validate(addr, name, secret)) =>
                    res.unwrap_or_else(|_| Err("Navidrome не ответил за 15 секунд. Проверьте подключение и повторите попытку.".into())),
            };
            let _ = s.window.clone().upgrade_in_event_loop(move |w| {
                if probe.is_closed() {
                    return;
                }
                match result {
                    Ok(server) => save_mode(&w, &s, flag, mode, Some(server)),
                    Err(message) => {
                        w.set_mode_error(message.into());
                        w.set_mode_change(ModeChange::Idle);
                    }
                }
            });
        });
    });
    restart
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_line_overrides_the_saved_mode_without_changing_it() {
        for (args, want) in [
            (vec![], Mode::Navidrome),
            (vec!["--free"], Mode::Free),
            (vec!["--spotify"], Mode::Spotify),
            (vec!["--play", "a.mp3"], Mode::Free),
            (vec!["a.flac"], Mode::Free),
            (vec!["--navidrome"], Mode::Navidrome),
        ] {
            assert_eq!(
                selection(Mode::Navidrome, args.into_iter().map(Into::into)),
                want
            );
        }
        let old: Settings = toml::from_str("[ui]\nliquid_glass=true").unwrap();
        assert_eq!(old.mode, Mode::Free);
        assert!(old.ui.liquid_glass);
        for mode in [Mode::Spotify, Mode::Free, Mode::Navidrome] {
            let next = Settings {
                mode,
                ..old.clone()
            };
            let text = toml::to_string(&next).unwrap();
            assert_eq!(toml::from_str::<Settings>(&text).unwrap(), next);
        }
    }
}
