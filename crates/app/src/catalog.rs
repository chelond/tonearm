//! Native file selection, file drops and catalog controls. Paths never go to Audius.
use crate::{AppWindow, Page, Senders, ui_state};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::path::PathBuf;
use tonearm_core::catalog::{Action, Edit, Status};
use tonearm_core::library::LibraryCommand;

fn choose(folder: bool, transfer: bool) -> Result<Vec<PathBuf>, ()> {
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        // The script is constant. File names leave the dialog only via stdout.
        let dialog = if transfer {
            "$d=New-Object Windows.Forms.OpenFileDialog; $d.Multiselect=$true; $d.Filter='Music library|*.json;*.zip;*.csv'; if($d.ShowDialog() -eq 'OK'){$d.FileNames}"
        } else if folder {
            "$d=New-Object Windows.Forms.FolderBrowserDialog; if($d.ShowDialog() -eq 'OK'){$d.SelectedPath}"
        } else {
            "$d=New-Object Windows.Forms.OpenFileDialog; $d.Multiselect=$true; $d.Filter='Audio|*.mp3;*.ogg;*.oga;*.flac;*.m4a;*.aac;*.wav;*.opus;*.aif;*.aiff'; if($d.ShowDialog() -eq 'OK'){$d.FileNames}"
        };
        std::process::Command::new("powershell.exe").creation_flags(0x08000000)
            .args(["-NoProfile","-STA","-Command",&format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; Add-Type -AssemblyName System.Windows.Forms; {dialog}")]).output()
    };
    #[cfg(not(windows))]
    let result = {
        let mut cmd = std::process::Command::new("zenity");
        cmd.arg("--file-selection");
        if transfer {
            cmd.args([
                "--title=Импорт медиатеки",
                "--multiple",
                "--separator=\n",
                "--file-filter=Музыка | *.zip *.json *.csv *.ZIP *.JSON *.CSV",
                "--file-filter=Все файлы | *",
            ]);
        } else if folder {
            cmd.arg("--title=Добавить музыку");
            cmd.arg("--directory");
        } else {
            cmd.args([
                "--multiple",
                "--separator=\n",
                "--file-filter=Музыка | *.mp3 *.MP3 *.flac *.FLAC *.ogg *.OGG *.oga *.OGA *.m4a *.M4A *.aac *.AAC *.wav *.WAV *.opus *.OPUS *.aif *.aiff *.AIF *.AIFF",
                "--file-filter=Все файлы | *",
            ]);
        }
        cmd.output().or_else(|_| {
            let mut k = std::process::Command::new("kdialog");
            if transfer {
                k.args([
                    "--getopenfilename",
                    ".",
                    "*.json *.zip *.csv",
                    "--multiple",
                    "--separate-output",
                ]);
            } else if folder {
                k.arg("--getexistingdirectory");
            } else {
                k.args([
                    "--getopenfilename",
                    ".",
                    "*.mp3 *.ogg *.flac *.oga *.wav *.aac *.m4a *.opus *.aif *.aiff",
                    "--multiple",
                    "--separate-output",
                ]);
            }
            k.output()
        })
    };
    let output = result.map_err(|_| ())?;
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(());
    }
    let paths = String::from_utf8(output.stdout).map_err(|_| ())?;
    Ok(paths
        .trim_start_matches('\u{feff}')
        .lines()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect())
}

impl Senders {
    // A missed refill can stop a one-song wave. Wait for room off the UI thread.
    pub(super) fn request_wave(&self, action: Action) {
        let tx = self.library.clone();
        self.rt.spawn(async move {
            let _ = tx.send(LibraryCommand::Catalog(action)).await;
        });
    }

    pub(super) fn catalog(&self, action: Action) {
        if self
            .library
            .try_send(LibraryCommand::Catalog(action))
            .is_err()
            && let Some(w) = self.window.upgrade()
        {
            w.set_notice("Медиатека занята. Повторите действие.".into());
            w.set_notice_is_error(true);
        }
    }
}

pub fn bind(w: &AppWindow, senders: &Senders) {
    let s = senders.clone();
    w.on_play_wave(move |discover| {
        if let Some(w) = s.window.upgrade() {
            s.request_wave(ui_state::with(|st| st.wave(&w, discover)));
        }
    });
    let s = senders.clone();
    w.on_leave_collection(move || s.catalog(Action::LeavePage));
    let s = senders.clone();
    w.on_artist_filter_edited(move |text| {
        if let Some(w) = s.window.upgrade() {
            ui_state::with(|st| st.filter_artist_cards(&w, &text));
        }
    });
    let s = senders.clone();
    w.on_pin(move |uri| {
        if let Some(action) = ui_state::with(|st| st.pin(&uri)) {
            s.catalog(action);
        }
    });
    let s = senders.clone();
    w.on_browse_files(move |page| {
        if let Some(w) = s.window.upgrade() {
            s.run(ui_state::with(|st| st.show_groups(&w, page)));
        }
    });
    w.on_row_options(|source, index| {
        ui_state::with(|st| st.options(source, usize::try_from(index).unwrap_or(usize::MAX)))
    });
    let s = senders.clone();
    w.on_mix_edit(move |mode, uri, name| {
        let name = name.to_string();
        let uri = uri.to_string();
        let edit = match mode {
            1 => Edit::Create { name, first: None },
            2 => {
                let Some(t) = ui_state::with(|st| st.pending_item.take()) else {
                    return;
                };
                if uri.is_empty() {
                    Edit::Create {
                        name,
                        first: Some(Box::new(t)),
                    }
                } else {
                    Edit::Add {
                        uri,
                        item: Box::new(t),
                    }
                }
            }
            3 => Edit::Rename { uri, name },
            4 => Edit::Delete(uri),
            _ => return,
        };
        s.catalog(Action::Playlist(edit));
    });
    let s = senders.clone();
    w.on_thumbnail(move |index, url| {
        if let Ok(index) = usize::try_from(index) {
            s.load_cover(url.to_string(), 80, ui_state::CoverTarget::Thumbnail(index));
        }
    });
    let s = senders.clone();
    w.on_pick_music(move |folder| {
        let s = s.clone();
        s.rt.clone().spawn_blocking(move || {
            let selected = choose(folder, false);
            let _ = s
                .window
                .clone()
                .upgrade_in_event_loop(move |w| match selected {
                    Ok(paths) if !paths.is_empty() => {
                        w.set_page(Page::Library);
                        s.catalog(Action::Import(paths));
                    }
                    Ok(_) => {}
                    Err(()) => {
                        w.set_page(Page::Library);
                        w.set_path_open(true);
                        w.set_notice(
                            "Диалог недоступен. Вставьте путь или перетащите музыку в окно.".into(),
                        );
                        w.set_notice_is_error(false);
                    }
                });
        });
    });
    let s = senders.clone();
    w.on_add_path(move |path| {
        let path = path.trim().trim_matches('"');
        if !path.is_empty() {
            let path = path
                .strip_prefix("~/")
                .and_then(|tail| directories::BaseDirs::new().map(|d| d.home_dir().join(tail)))
                .unwrap_or_else(|| PathBuf::from(path));
            s.catalog(Action::Import(vec![path]));
        }
    });
    let s = senders.clone();
    w.on_forget_path(move |path| s.catalog(Action::Forget(path.as_str().into())));
    let s = senders.clone();
    w.on_rescan(move || s.run(vec![ui_state::Effect::Library(LibraryCommand::Refresh)]));
    let s = senders.clone();
    w.on_source_changed(move || {
        if let Some(w) = s.window.upgrade() {
            let fx = ui_state::with(|st| st.reset_search(&w));
            s.run(fx);
        }
    });
    let s = senders.clone();
    w.on_favorite_current(move || {
        let fx = ui_state::with(|st| st.favorite_current());
        s.run(fx);
    });
    let s = senders.clone();
    if w.get_navidrome() || !w.get_independent() {
        return;
    }
    // Batch a multi-file drop before starting the directory scan.
    let dropped = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let timer = slint::Timer::default();
    w.window().on_winit_window_event(move |_, event| {
        if let WindowEvent::DroppedFile(path) = event {
            dropped.borrow_mut().push(path.clone());
            let batch = dropped.clone();
            let s = s.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(120),
                move || {
                    if let Some(w) = s.window.upgrade() {
                        w.set_page(Page::Library);
                    }
                    s.catalog(Action::Import(batch.take()));
                },
            );
        }
        EventResult::Propagate
    });
}

pub fn server_status(w: &AppWindow, s: &Senders, status: Status) {
    let done = w.get_scanning() && !status.scanning;
    w.set_scanning(status.scanning);
    w.set_file_count(status.count as i32);
    if done {
        crate::art::clear();
        s.run(ui_state::with(|st| st.server_refreshed(w)));
    }
}

pub fn status(w: &AppWindow, s: &Senders, status: Status) {
    if w.get_navidrome() {
        ui_state::with(|st| st.set_favorites(w, status.favorites));
        return;
    }
    let done = w.get_scanning() && !status.scanning;
    if done {
        crate::art::clear();
    }
    let changed = status.count as i32 != w.get_file_count();
    w.set_scanning(status.scanning);
    w.set_file_count(status.count as i32);
    w.set_skipped(status.skipped as i32);
    w.set_music_paths(ModelRc::new(VecModel::from(
        status
            .roots
            .iter()
            .map(|p| p.to_string_lossy().as_ref().into())
            .collect::<Vec<slint::SharedString>>(),
    )));
    let fx = ui_state::with(|st| {
        st.set_favorites(w, status.favorites);
        if done || changed {
            st.invalidate_files();
            if w.get_page() == Page::Collection
                && w.get_active_uri().starts_with("local:")
                && let Some(req) = st.current.clone()
            {
                return st.open(w, req, false);
            }
            if matches!(w.get_search_source(), 1 | 3) {
                return st.reset_search(w);
            }
        }
        Vec::new()
    });
    s.run(fx);
}

pub fn finish_import(w: &AppWindow, result: Result<String, String>) {
    w.set_import_busy(false);
    w.set_import_failed(result.is_err());
    let message = result.unwrap_or_else(|e| e);
    w.set_import_message(message.clone().into());
    if !w.get_import_open() {
        w.set_notice_is_error(w.get_import_failed());
        w.set_notice(message.into());
    }
}

pub fn bind_import(
    w: &AppWindow,
    senders: &Senders,
    source: Option<tonearm_core::catalog::unified::Source>,
) {
    let s = senders.clone();
    w.on_import_library(move |account, path| {
        let Some(w) = s.window.upgrade() else { return };
        if w.get_import_busy() {
            return;
        }
        if std::env::var_os("TONEARM_UI_PREVIEW").is_some() {
            return finish_import(&w, Err("Импорт отключён в демонстрации.".into()));
        }
        let source = source.clone();
        let path = path.trim().to_owned();
        let weak = s.window.clone();
        let tx = s.library.clone();
        w.set_import_busy(true);
        w.set_import_failed(false);
        w.set_import_message(
            if account {
                "Читаем любимые треки и плейлисты…"
            } else {
                "Читаем выгрузку…"
            }
            .into(),
        );
        s.rt.spawn(async move {
            let result = async {
                if account {
                    let source =
                        source.ok_or("Для прямого импорта подключите Spotify или Navidrome.")?;
                    tokio::time::timeout(std::time::Duration::from_secs(600), source.import())
                        .await
                        .map_err(|_| "Сервис долго не отвечает. Попробуйте импорт из файла.")?
                        .map(Some)
                } else {
                    tokio::task::spawn_blocking(move || {
                        let paths = if path.is_empty() {
                            choose(false, true).map_err(|_| "Вставьте путь к файлу в поле ниже.")?
                        } else {
                            let path = path
                                .strip_prefix("~/")
                                .and_then(|tail| {
                                    directories::BaseDirs::new().map(|d| d.home_dir().join(tail))
                                })
                                .unwrap_or_else(|| PathBuf::from(path));
                            vec![path]
                        };
                        if paths.is_empty() {
                            return Ok(None);
                        }
                        tonearm_core::catalog::import::files(paths).map(Some)
                    })
                    .await
                    .map_err(|_| "Не удалось прочитать файл.")?
                }
            }
            .await;
            let result = match result {
                Ok(Some(batch)) => {
                    if tx
                        .send(LibraryCommand::Catalog(Action::Merge(Box::new(batch))))
                        .await
                        .is_ok()
                    {
                        return;
                    }
                    Err("Медиатека недоступна".into())
                }
                Ok(None) => Ok(String::new()),
                Err(e) => Err(e),
            };
            let _ = weak.upgrade_in_event_loop(move |w| finish_import(&w, result));
        });
    });
}
