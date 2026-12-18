//! Exercise the real callbacks and channels without a desktop, audio device,
//! account or network. A child process isolates config and the Slint platform.
use super::*;
use slint::platform::{
    self, EventLoopProxy, Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow,
};
use slint::{ComponentHandle, EventLoopError, Global, PhysicalSize, PlatformError, Rgb8Pixel};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc as sync;
use std::time::Instant;

type EventFn = Box<dyn FnOnce() + Send>;
struct Proxy(sync::Sender<EventFn>);
impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, f: EventFn) -> Result<(), EventLoopError> {
        self.0
            .send(f)
            .map_err(|_| EventLoopError::EventLoopTerminated)
    }
}
// Hand the next application window its own framebuffer. Tooltips and
// transient popups can allocate other windows without replacing the main one.
struct Display {
    next: Rc<Cell<Option<Rc<MinimalSoftwareWindow>>>>,
    proxy: sync::Sender<EventFn>,
}
impl Platform for Display {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self
            .next
            .take()
            .unwrap_or_else(|| MinimalSoftwareWindow::new(Default::default())))
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.proxy.clone())))
    }
}

#[cfg(target_os = "linux")]
#[test]
fn independent_desktop() {
    desktop(false);
}

#[test]
fn navidrome_desktop() {
    desktop(true);
}

fn desktop(navidrome: bool) {
    if std::env::var_os("TONEARM_ISOLATED_UI_TEST").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("tonearm")).unwrap();
        std::fs::write(
            dir.join("tonearm/config.toml"),
            "[update]\ncheck=false\n[ui]\nnotifications=false\n",
        )
        .unwrap();
        let audio = ["!default", "pipewire", "pulse", "jack", "oss"]
            .map(|name| format!("pcm.{name} {{ type null }}\n"))
            .concat();
        std::fs::write(dir.join("asound.conf"), audio).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                if navidrome {
                    "headless::navidrome_desktop"
                } else {
                    "headless::independent_desktop"
                },
                "--nocapture",
            ])
            .env("TONEARM_ISOLATED_UI_TEST", "1")
            .env("XDG_CONFIG_HOME", dir)
            .env("XDG_DATA_HOME", dir)
            .env("XDG_CACHE_HOME", dir)
            .env("HOME", dir)
            .env("ALSA_CONFIG_PATH", dir.join("asound.conf"))
            .env("SLINT_BACKEND", "test")
            .env_remove("TONEARM_UI_PREVIEW")
            .env_remove("TONEARM_THEME")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    if navidrome {
        mock_navidrome();
    }
    let display = MinimalSoftwareWindow::new(Default::default());
    let (tx, rx) = sync::channel();
    let next = Rc::new(Cell::new(Some(display.clone())));
    platform::set_platform(Box::new(Display {
        next: next.clone(),
        proxy: tx,
    }))
    .unwrap();
    let pump = || {
        platform::update_timers_and_animations();
        while let Ok(f) = rx.try_recv() {
            f();
        }
    };
    let wait = |condition: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !condition() {
            pump();
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "timeout waiting for Tonearm"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
    };
    let click = |w: &AppWindow, x, y| {
        use slint::platform::{PointerEventButton, WindowEvent};
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        pump();
    };
    let chord = |win: &slint::Window, key: &str| {
        use slint::platform::{Key, WindowEvent};
        for text in [Key::Control.into(), key.into()] {
            win.dispatch_event(WindowEvent::KeyPressed { text });
        }
        for text in [key.into(), Key::Control.into()] {
            win.dispatch_event(WindowEvent::KeyReleased { text });
        }
        pump();
    };
    let ctrl_key = |w: &AppWindow, key: &str| chord(w.window(), key);
    let render = |display: &MinimalSoftwareWindow, name: &str, width: u32, height: u32| {
        let Some(dir) = std::env::var_os("TONEARM_SCREENSHOTS") else {
            return;
        };
        let size = PhysicalSize::new(width, height);
        display.set_size(size);
        let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
        for _ in 0..3 {
            pump();
            display.request_redraw();
            let start = Instant::now();
            display.draw_if_needed(|r| {
                r.render(&mut pixels, width as usize);
            });
            if std::env::var_os("TONEARM_FRAME_TIMES").is_some() {
                eprintln!("frame {name} {width}x{height}: {:?}", start.elapsed());
            }
            std::thread::sleep(Duration::from_millis(270));
        }
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        image::save_buffer(
            std::path::Path::new(&dir).join(format!("{name}.png")),
            &bytes,
            width,
            height,
            image::ColorType::Rgb8,
        )
        .unwrap();
    };
    let mut closing = None;
    run(|w, senders| {
        display.set_size(PhysicalSize::new(1280, 800));
        w.show()?;
        assert!(w.get_independent());
        assert_eq!(w.get_auth_view(), AuthView::LoggedIn);
        if navidrome {
            assert!(w.get_navidrome());
            assert_eq!(w.get_mode_index(),2);
            assert!(!w.get_show_sources());
            wait(&|| !w.get_scanning() && w.get_file_count()==1 && w.get_home_tiles().iter().any(|t|t.has_image));
            render(&display,"navidrome",1280,800);
            w.set_page(Page::Search);
            w.set_search_query("маяк".into());
            w.invoke_search_edited("маяк".into());
            wait(&||w.get_search_tracks().row_count()==1);
            w.invoke_open(1,"nav:all".into());
            wait(&|| !w.get_page_loading() && w.get_page_tracks().row_count()==1);
            w.invoke_play_row(0);
            wait(&|| w.get_notice_is_error() || (w.get_track_title()=="Маяк" && w.get_play_view()==PlayView::Stopped));
            assert!(!w.get_notice_is_error(),"{}",w.get_notice());
            w.set_page_filter("маяк".into());
            w.invoke_page_filter_edited("маяк".into());
            w.set_page_sort(1);
            w.invoke_page_sort_changed(1);
            w.invoke_rescan();
            wait(&|| !w.get_scanning() && w.get_file_count()==2 && w.get_page_tracks().row_count()==2);
            assert_eq!(w.get_page_filter(),"маяк");
            assert_eq!(w.get_page_sort(),1);
            w.invoke_favorite_current();
            wait(&||w.get_track_liked());
            assert!(modes::profile().to_string_lossy().starts_with("navidrome-"));
            // Smart playlists get their tracks from their rule, never from getPlaylist.
            w.invoke_open(1,smart::uri("on-repeat").into());
            wait(&||!w.get_page_loading());
            assert!(w.get_page_smart());
            let effects=ui_state::with(|st|st.on_library(w,LibraryEvent::LocalCollections{albums:vec![],artists:vec![]}));
            assert!(!effects.iter().any(|e|matches!(e,Effect::Open(_))));
            w.set_page(Page::Library);
            w.invoke_show_import();
            render(&display,"import-server",960,600);
            w.invoke_import_library(true,"".into());
            wait(&||!w.get_import_busy());
            assert!(!w.get_import_failed(),"{}",w.get_import_message());
            assert_eq!(w.get_liked_count(),2);
            w.set_import_open(false);
            w.invoke_open_liked();
            wait(&||!w.get_page_loading() && w.get_page_tracks().row_count()==2);
            w.invoke_open(1,"nav:all".into());
            wait(&||!w.get_page_loading() && w.get_page_tracks().row_count()==2);
            // The mock server has a matching recording. Decode that one
            // while retaining the Spotify identity in the shared queue.
            let data=Settings::path().unwrap().with_file_name("Playlist1.json");
            std::fs::write(&data,r#"{"playlists":[{"name":"Из Spotify","items":[{"track":{"trackName":"Маяк в тумане","artistName":"Лунный свет","albumName":"Берег","trackUri":"spotify:track:0123456789ABCDEFGHIJKL"}}]}]}"#).unwrap();
            w.invoke_show_import();
            w.invoke_import_library(false,data.to_string_lossy().as_ref().into());
            wait(&||!w.get_import_busy());
            assert!(!w.get_import_failed(),"{}",w.get_import_message());
            w.set_import_open(false);
            let list=w.get_playlists().iter().find(|p|p.name=="Из Spotify").unwrap();
            w.invoke_open(1,list.uri);
            wait(&||!w.get_page_loading() && w.get_page_tracks().row_count()==1);
            w.invoke_play_row(0);
            wait(&|| w.get_notice_is_error() || (w.get_track_title()=="Маяк в тумане" && w.get_duration_ms()>0 && w.get_play_view()==PlayView::Stopped));
            assert!(!w.get_notice_is_error(),"{}",w.get_notice());
            assert_eq!(ui_state::with(|st|st.playing_uri.clone()),"spotify:track:0123456789ABCDEFGHIJKL");
            // A successful check may persist a new login in the isolated store.
            let url = Settings::load().navidrome.url;
            w.invoke_switch_mode(2,url.into(),"new-user".into(),"mock-secret".into());
            wait(&|| Settings::load().navidrome.username=="new-user");
            let saved = Settings::load();
            assert_eq!(saved.mode,tonearm_core::config::Mode::Navidrome);
            let id = tonearm_core::catalog::navidrome::credential_id(&saved.navidrome);
            assert_eq!(modes::store().get(&id).unwrap().unwrap().expose(),"mock-secret");
            assert!(!std::fs::read_to_string(Settings::path().unwrap()).unwrap().contains("mock-secret"));
            closing=Some(Instant::now());
            return w.hide();
        }
        wait(&|| w.get_home_tiles().row_count() == 8 && w.get_playlists().row_count() > 0);
        wait(&|| w.get_home_tiles().iter().all(|t| t.has_image));
        let capture = |name: &str, width, height| {
            if w.get_liquid_glass() && std::env::var_os("TONEARM_SCREENSHOTS").is_some() {
                display.set_size(PhysicalSize::new(width, height));
                wait(&|| w.get_scene_ready());
            }
            render(&display, name, width, height);
            if w.get_liquid_glass() && std::env::var_os("TONEARM_SCREENSHOTS").is_some() {
                assert!(w.get_scene_ready(), "lost the glass background on {name}");
            }
        };
        assert_eq!(w.get_search_source(), 3);
        assert!(!w.get_wave_ready());
        capture("home", 1280, 800);
        assert!(!w.get_liquid_glass());
        let screens = std::env::var_os("TONEARM_SCREENSHOTS").is_some();
        if screens {
            click(w, 193., 37.);
        } else {
            w.invoke_select_style(true);
        }
        assert!(w.get_liquid_glass());
        wait(&|| w.get_scene_ready());
        assert_eq!(Theme::get(w).get_frost().size().width, 300);
        wait(&|| Settings::load().ui.liquid_glass);
        capture("glass-home", 1280, 800);
        assert_eq!(w.get_mode_index(),0);
        if screens {click(w,47.,652.);}else{w.invoke_show_modes();}
        assert!(w.get_modes_open());
        capture("modes",1280,800);
        if screens {click(w,643.,380.);}else{w.set_mode_target(1);}
        assert_eq!(w.get_mode_target(),1);
        capture("modes-spotify",960,600);
        if screens {click(w,677.,275.);}else{w.set_mode_target(2);}
        assert_eq!(w.get_mode_target(),2);
        capture("modes-server",960,600);
        check_cancel_connection(w, &wait, |w| {
            if screens {
                capture("modes-checking",960,600);
                click(w,726.,498.);
            } else {
                w.invoke_cancel_mode_check();
            }
        });
        w.set_modes_open(false);
        capture("glass-small", 960, 600);
        w.set_page(Page::Settings);
        capture("glass-settings", 1280, 800);
        if screens {
            click(w, 1104., 303.);
        } else {
            w.set_reduce_transparency(true);
            w.invoke_settings_changed();
        }
        assert!(w.get_reduce_transparency());
        wait(&|| Settings::load().ui.reduce_transparency);
        // The same settings restore both switches on the next launch.
        let saved = Settings::load();
        w.set_liquid_glass(false);
        w.set_reduce_transparency(false);
        show_settings(w, &saved);
        assert!(w.get_liquid_glass() && w.get_reduce_transparency());
        capture("glass-dense", 1280, 800);
        if screens {
            click(w, 1104., 303.);
            click(w, 566., 192.);
        } else {
            w.set_reduce_transparency(false);
            w.invoke_select_style(false);
        }
        assert!(!w.get_reduce_transparency());
        assert!(!w.get_liquid_glass());
        wait(&|| !Settings::load().ui.liquid_glass);
        assert_eq!(w.get_page(), Page::Settings);
        assert_eq!(w.get_theme_id(), "graphite");
        ctrl_key(w, "g");
        assert!(w.get_liquid_glass());
        ctrl_key(w, "п");
        assert!(!w.get_liquid_glass());
        for (query, enabled) in [("стекло", true), ("liquid glass", false)] {
            w.invoke_palette_edited(query.into());
            assert_eq!(w.get_palette_items().row_data(0).unwrap().icon, "drop");
            w.invoke_palette_activate(0);
            wait(&|| w.get_liquid_glass() == enabled);
        }
        w.set_page(Page::Home);
        capture("wide", 1851, 1208);
        capture("small", 960, 600);
        w.set_page(Page::Library);
        assert!(w.get_show_sources());
        capture("empty", 1280, 800);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/audio");
        w.invoke_add_path(dir.to_string_lossy().as_ref().into());
        wait(&|| !w.get_scanning() && w.get_file_count() == 3);
        assert!(!w.get_show_sources());
        assert!(w.get_wave_ready());
        w.set_page(Page::Home);
        capture("wave", 1280, 800);
        w.set_discover_more(true);
        capture("wave-small", 960, 600);
        w.set_page(Page::Library);
        capture("library", 960, 650);
        w.invoke_select_style(true);
        capture("glass-library", 1280, 800);
        if screens {
            click(w, 965., 60.);
            assert!(w.get_show_sources());
            capture("glass-import", 1280, 800);
            click(w, 965., 60.);
            assert!(!w.get_show_sources());
        }
        w.invoke_select_style(false);
        w.set_library_tab(1);
        w.invoke_browse_files(0);
        let albums = w.get_library_tiles();
        assert_eq!(albums.row_count(), 1);
        assert_eq!(albums.row_data(0).unwrap().title, "Полночь");
        capture("albums", 1280, 800);
        w.set_library_tab(2);
        w.invoke_browse_files(0);
        assert_eq!(
            w.get_library_tiles().row_data(0).unwrap().title,
            "Лунный свет"
        );
        w.set_library_tab(0);
        w.invoke_browse_files(0);
        w.invoke_open(1, "local:all".into());
        wait(&|| !w.get_page_loading());
        assert_eq!(w.get_page_tracks().row_count(), 3);
        let first = w.get_page_tracks().row_data(0).unwrap();
        assert_eq!(first.title, "Эхо");
        assert!(first.artist_uri.starts_with("local:artist:"));
        assert!(first.album_uri.starts_with("local:album:"));
        capture("tracks", 1280, 800);
        w.invoke_row_action(0, 0, 3);
        wait(&|| w.get_liked_count() == 1 && w.get_page_tracks().row_data(0).unwrap().liked);
        w.invoke_open_liked();
        wait(&|| !w.get_page_loading());
        assert_eq!(w.get_page_tracks().row_count(), 1);
        assert!(w.get_page_tracks().row_data(0).unwrap().liked);
        w.invoke_row_action(0, 0, 3);
        wait(&|| w.get_liked_count() == 0);
        assert_eq!(w.get_page_tracks().row_count(), 0);
        w.set_page(Page::Search);
        // Deliver catalog responses without making a network request. A late
        // reply from another source must not replace the music results.
        w.set_notice("".into());
        check_everywhere(w, senders, &capture);
        w.set_search_source(2);
        w.set_search_query("хаски".into());
        ui_state::with(|st| {
            let _ = st.search_edited(w, "хаски");
        });
        let mut result = artist_results();
        // The summary displays only six of the matches. Extra rows must not
        // eagerly request their artwork before the track tab is opened.
        for i in 6..48 {
            let mut item = result.tracks[0].clone();
            item.uri = format!("music:track:fixture{i:04}");
            item.title = format!("Тестовый трек {i}");
            result.tracks.push(item);
        }
        apply_library(
            w,
            senders,
            LibraryEvent::MusicSearch {
                query: "хаски".into(),
                result: Ok(result),
            },
        );
        apply_library(
            w,
            senders,
            LibraryEvent::SearchError {
                query: "хаски".into(),
                message: "stale".into(),
            },
        );
        assert_eq!(w.get_search_best().title, "Хаски");
        assert_eq!(w.get_search_tracks().row_count(), 48);
        assert!(w.get_search_status().is_empty());
        capture("artist-fixture", 1280, 800);
        if screens {
            click(w, 437., 58.);
        }
        ctrl_key(w, "g");
        assert!(w.get_liquid_glass());
        assert_eq!(w.get_search_query(), "хаски");
        capture("glass-search", 1280, 800);
        let layout = w.get_glass_layout();
        let scene = w.get_glass_scene();
        w.set_queue_open(true);
        assert_eq!(w.get_glass_layout(), layout);
        assert_eq!(w.get_glass_scene(), scene);
        capture("glass-queue", 1490, 900);
        if screens {
            assert_eq!(w.get_rendered_layout().queue, 340);
        }
        w.set_queue_open(false);
        w.invoke_select_style(false);
        capture("artist-wide", 1851, 1208);
        if std::env::var_os("TONEARM_SCREENSHOTS").is_some() {
            let rows = w.get_search_tracks();
            wait(&|| rows.iter().take(6).all(|t| t.has_image));
            assert!(rows.iter().skip(6).all(|t| !t.has_image));
            w.set_search_tab(1);
            w.invoke_search_tab_changed(1);
            capture("all-songs", 1280, 800);
            wait(&|| rows.row_data(6).unwrap().has_image);
            assert!(!rows.row_data(47).unwrap().has_image);
        }
        w.set_search_source(1);
        w.invoke_source_changed();
        w.set_search_query("лунный свет".into());
        w.invoke_search_edited("лунный свет".into());
        wait(&|| w.get_search_tracks().row_count() == 3 && w.get_search_has_best());
        let artist = w.get_search_best();
        assert_eq!(artist.kind, 3);
        assert_eq!(artist.title, "Лунный свет");
        w.invoke_pin(artist.uri.clone());
        wait(&|| w.get_search_pinned());
        w.invoke_row_action(1, 1, 3);
        wait(&|| w.get_search_tracks().row_data(1).is_some_and(|t| t.liked));
        w.set_notice("".into());
        capture("artist", 1280, 800);
        let rendered = std::env::var_os("TONEARM_SCREENSHOTS").is_some();
        if rendered {
            // Exercise the actual hit targets in the rendered search rows,
            // including the compact layout where the album field is hidden.
            click(w, 813., 336.);
            assert_eq!(w.get_page(), Page::Collection);
            wait(&|| !w.get_page_loading());
            assert_eq!(w.get_page_title(), "Полночь");
            w.invoke_back();
            assert_eq!(w.get_page(), Page::Search);
        }
        capture("artist-small", 960, 600);
        if rendered {
            click(w, 385., 346.);
            assert_eq!(w.get_page(), Page::Collection);
        } else {
            w.invoke_open(3, artist.uri.clone());
        }
        wait(&|| !w.get_page_loading());
        assert_eq!(w.get_page_title(), "Лунный свет");
        assert_eq!(w.get_page_tiles().row_count(), 1);
        assert_eq!(w.get_artist_lists().row_count(), 0);
        assert_eq!(w.get_page_tracks().row_count(), 3);
        capture("profile-local", 1280, 800);
        if rendered {
            click(w, 448., 279.);
            assert_eq!(w.get_artist_tab(), 1);
        } else {
            w.set_artist_tab(1);
        }
        w.set_artist_filter("полно".into());
        w.invoke_artist_filter_edited("полно".into());
        assert_eq!(w.get_artist_matches().row_count(), 1);
        capture("profile-local-album", 1280, 800);
        if rendered {
            click(w, 342., 396.);
            assert_eq!(w.get_active_uri(), first.album_uri);
        } else {
            w.invoke_open(2, w.get_page_tiles().row_data(0).unwrap().uri);
        }
        wait(&|| w.get_page_title()=="Полночь" && !w.get_page_loading());
        w.invoke_back();
        wait(&|| w.get_page_title()=="Лунный свет" && !w.get_page_loading());
        assert_eq!(w.get_artist_tab(), 1);
        assert_eq!(w.get_artist_filter(), "полно");
        assert_eq!(w.get_artist_matches().row_count(), 1);
        w.invoke_back();
        assert_eq!(w.get_page(), Page::Search);
        assert_eq!(w.get_search_query(), "лунный свет");
        w.invoke_row_action(1, 1, 3);
        wait(&|| !w.get_search_tracks().row_data(1).unwrap().liked);
        w.set_library_tab(3);
        w.invoke_browse_files(0);
        assert_eq!(w.get_library_tiles().row_data(0).unwrap().uri, artist.uri);
        w.invoke_pin(artist.uri);
        wait(&|| !w.get_search_pinned() && w.get_library_tab() == 0);
        w.set_search_query("озера".into());
        w.invoke_search_edited("озера".into());
        wait(&|| w.get_search_tracks().row_count() == 1);
        assert_eq!(w.get_search_tracks().row_data(0).unwrap().title, "Озёра");
        w.set_notice("".into());
        capture("search", 1280, 800);
        w.set_search_query("".into());
        w.invoke_search_edited("".into());
        let recent = w.get_recent_queries();
        assert_eq!(recent.row_count(), 2);
        assert_eq!(recent.row_data(0).unwrap(), "озера");
        w.invoke_select_style(true);
        capture("glass-recents", 1280, 800);
        w.set_search_source(2);
        w.invoke_source_changed();
        assert_eq!(w.get_recent_queries().row_count(), 0);
        capture("glass-discover", 1280, 800);
        w.set_search_source(1);
        w.invoke_source_changed();
        w.invoke_forget_query(1);
        assert_eq!(w.get_recent_queries().row_count(), 1);
        let q = w.get_recent_queries().row_data(0).unwrap();
        w.invoke_revisit_query(q);
        wait(&|| w.get_search_tracks().row_count() == 1);
        assert_eq!(w.get_search_query(), "озера");
        w.invoke_forget_query(-1);
        assert_eq!(w.get_recent_queries().row_count(), 0);
        w.invoke_select_style(false);
        w.set_queue_open(true);
        capture("queue-small", 960, 600);
        w.set_queue_open(false);
        w.set_notice_is_error(true);
        w.set_notice("Эта песня не воспроизводится без входа или недоступна в вашей сети. Попробуйте другую запись.".into());
        capture("notice", 960, 600);
        w.set_notice("".into());
        w.set_notice_is_error(false);
        w.invoke_row_action(1, 0, 6);
        assert_eq!(w.get_mix_dialog(), 2);
        w.invoke_mix_edit(2, "".into(), "Утро".into());
        w.set_mix_dialog(0);
        wait(&|| w.get_playlists().row_count() == 2);
        let id = w.get_playlists().row_data(1).unwrap().uri;
        assert!(id.starts_with("mix:"));
        w.invoke_row_action(1, 0, 6);
        capture("mix", 1280, 800);
        w.set_mix_dialog(0);
        w.invoke_open(1, id.clone());
        wait(&|| !w.get_page_loading());
        assert_eq!(w.get_page_tracks().row_count(), 1);
        w.invoke_mix_edit(3, id.clone(), "Ночь".into());
        wait(&|| !w.get_page_loading() && w.get_page_title() == "Ночь");
        w.invoke_open(3, first.artist_uri.clone());
        wait(&|| w.get_page_title()=="Лунный свет" && w.get_artist_lists().row_count()==1);
        assert_eq!(w.get_artist_lists().row_data(0).unwrap().title, "Ночь");
        w.set_notice("".into());
        capture("profile-compact", 960, 600);
        if rendered {
            click(w, 551., 240.);
            assert_eq!(w.get_artist_tab(), 2);
        } else {
            w.set_artist_tab(2);
        }
        capture("profile-local-lists", 960, 600);
        if rendered {
            click(w, 340., 335.);
            assert_eq!(w.get_active_uri(), id);
        } else {
            w.invoke_open(1, w.get_artist_lists().row_data(0).unwrap().uri);
        }
        wait(&|| w.get_page_title()=="Ночь" && !w.get_page_loading());
        w.invoke_row_action(0, 0, 7);
        wait(&|| !w.get_page_loading() && w.get_page_tracks().row_count() == 0);
        w.invoke_mix_edit(4, id, "".into());
        wait(&|| w.get_page() == Page::Library && w.get_playlists().row_count() == 1);
        w.set_page(Page::Settings);
        capture("settings", 1280, 800);
        w.invoke_theme_picked("light".into());
        w.set_page(Page::Home);
        capture("light", 1280, 800);
        w.invoke_open(1, "local:all".into());
        wait(&|| !w.get_page_loading());
        senders.catalog(tonearm_core::catalog::Action::PlayFiles(vec![dir.join("short.ogg")]));
        wait(&|| w.get_track_title() == "Озёра" && w.get_play_view() == PlayView::Stopped);
        assert_eq!(w.get_music_paths().row_count(),1);
        w.set_page(Page::Home);
        w.set_notice("".into());
        w.invoke_play_wave(true);
        wait(&|| w.get_notice().starts_with("Моя волна"));
        // The real catalog contains only three files. A fourth upcoming
        // track can only appear after a successful asynchronous refill.
        wait(&|| ui_state::with(|st| st.queue.wave.is_some() && st.queue.upcoming.len() >= 4));
        let id = ui_state::with(|st| st.queue.wave.as_ref().unwrap().id);
        assert!(ui_state::with(|st| st.queue.upcoming.windows(2).all(|p| p[0].uri != p[1].uri)));
        // A late refill from this generation must not take over a new queue.
        w.invoke_open(1,"local:all".into());
        wait(&|| !w.get_page_loading() && w.get_page_tracks().row_count()==3);
        w.invoke_play_row(0);
        wait(&|| ui_state::with(|st|st.queue.wave.is_none()));
        let fx = ui_state::with(|st| st.on_library(w,LibraryEvent::Wave {
            id,refill:true,tracks:artist_results().tracks
        }));
        assert!(fx.is_empty());

        wait(&|| {
            w.get_notice_is_error()
                || (w.get_track_title() == "Маяк" && w.get_play_view() == PlayView::Stopped)
        });
        assert!(!w.get_notice_is_error(), "{}", w.get_notice());
        assert!(w.get_duration_ms() > 1400);
        w.invoke_favorite_current();
        wait(&|| w.get_track_liked());
        w.set_page(Page::Home);
        w.set_notice("".into());
        capture("deck", 1280, 800);
        w.invoke_select_style(true);
        capture("glass-light", 1280, 800);
        w.invoke_theme_picked("graphite".into());
        assert!(w.get_liquid_glass());
        capture("glass-deck", 1280, 800);
        // Process the page change before interacting with the player, even
        // when there are no screenshot passes pumping the event loop.
        pump();
        let before = w.get_position_ms();
        if screens {
            // The sleeve on Home and the cover on the bar open the same view.
            click(w, 965., 215.);
            assert!(w.get_listening());
            click(w, 1195., 54.);
            assert!(!w.get_listening());
            click(w, 55., 746.);
        } else {
            w.invoke_show_listening();
        }
        assert!(w.get_listening());
        assert_eq!(w.get_page(), Page::Home);
        assert_eq!(w.get_position_ms(), before);
        let original_queue = w.get_queue_items();
        let original_duration = w.get_duration_ms();
        // Simulate a populated queue without contacting a remote service.
        w.set_queue_items(slint::ModelRc::new(slint::VecModel::from(vec![
            QueueRow {
                code: "1".into(),
                title: "Озёра".into(),
                artist: "Лунный свет".into(),
                manual: true,
            },
            QueueRow {
                code: "2".into(),
                title: "Эхо".into(),
                artist: "Лунный свет".into(),
                manual: false,
            },
        ])));
        w.set_duration_ms(203_000);
        w.set_position_ms(74_000);
        w.set_play_view(PlayView::Playing);
        // Preview the analyser without depending on an audio device.
        let original_spectrum = w.get_spectrum();
        let original_visualizer = w.get_set_visualizer();
        if screens {
            let frame: [f32; effects::spectrum::BARS] = [
                0.88, 0.59, 0.71, 0.46, 0.33, 0.49, 0.76, 0.55, 0.31, 0.18, 0.38, 0.25, 0.12, 0.07,
            ];
            w.set_spectrum(slint::ModelRc::new(slint::VecModel::from(frame.to_vec())));
            w.set_set_visualizer(1);
        }
        capture("glass-record", 1280, 800);
        if screens && std::env::var_os("TONEARM_FRAME_TIMES").is_some() {
            // Approximate a compositor reusing its last buffer. The full-frame
            // captures above use fresh buffers to make different pages comparable.
            use slint::platform::software_renderer::RepaintBufferType;
            let mut pixels = vec![Rgb8Pixel::default(); 1280 * 800];
            let cached = w.get_glass_scene();
            for frame in 0..6 {
                w.set_position_ms(74_000 + frame * 1_000);
                pump();
                display.request_redraw();
                let start = Instant::now();
                display.draw_if_needed(|r| {
                    r.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                    r.render(&mut pixels, 1280);
                    if frame == 5 {
                        r.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                    }
                });
                eprintln!("progress frame {frame}: {:?}", start.elapsed());
                assert_eq!(w.get_glass_scene(), cached);
                std::thread::sleep(Duration::from_millis(32));
            }
            w.set_position_ms(74_000);
        }
        let mini_display = MinimalSoftwareWindow::new(Default::default());
        next.set(Some(mini_display.clone()));
        w.invoke_toggle_mini();
        assert!(w.get_mini_open());
        mini_display.set_size(PhysicalSize::new(380, 104));
        render(&mini_display, "glass-mini", 380, 104);
        chord(mini_display.window(), "g");
        assert!(!w.get_liquid_glass());
        render(&mini_display, "mini", 380, 104);
        chord(mini_display.window(), "п");
        assert!(w.get_liquid_glass());
        assert!(w.get_listening());
        w.invoke_toggle_mini();
        assert!(!w.get_mini_open());
        pump();
        if screens {
            click(w, 772., 641.);
            assert!(w.get_queue_open());
            click(w, 790., 106.);
            assert!(!w.get_queue_open());
            assert!(w.get_listening());
        }
        capture("glass-record-small", 960, 600);
        capture("glass-record-tall", 1258, 1374);
        if screens {
            let title = w.get_track_title();
            w.set_track_title("Полночь у моря и очень длинное название песни (концертная запись)".into());
            capture("glass-long", 960, 600);
            w.set_track_title(title);
            w.invoke_theme_picked("light".into());
            capture("glass-record-light", 1280, 800);
            w.invoke_theme_picked("graphite".into());
        }
        w.invoke_select_style(false);
        assert!(w.get_listening());
        assert_eq!(w.get_position_ms(), 74_000);
        capture("record", 1280, 800);
        if screens {
            w.set_set_visualizer(0);
            capture("record-quiet", 1280, 800);
            w.set_spectrum(original_spectrum);
            w.set_set_visualizer(original_visualizer);
            // Seek halfway along the expanded timeline, away from the bar.
            click(w, 1014., 369.);
            assert!((100_000..103_000).contains(&w.get_position_ms()));
            assert!(w.get_listening());
            w.set_position_ms(74_000);
        }
        ctrl_key(w, "e");
        assert!(!w.get_listening());
        ctrl_key(w, "у");
        assert!(w.get_listening());
        w.window().dispatch_event(platform::WindowEvent::KeyPressed {
            text: platform::Key::Escape.into(),
        });
        w.window().dispatch_event(platform::WindowEvent::KeyReleased {
            text: platform::Key::Escape.into(),
        });
        assert!(!w.get_listening());
        w.invoke_select_style(true);
        w.set_queue_open(true);
        capture("glass-playing-queue", 960, 600);
        w.set_queue_open(false);
        w.invoke_palette_edited("развернуть".into());
        assert_eq!(w.get_palette_items().row_data(0).unwrap().icon, "expand");
        w.invoke_palette_activate(0);
        wait(&|| w.get_listening());
        w.invoke_palette_edited("главная".into());
        w.invoke_palette_activate(0);
        assert!(!w.get_listening());
        w.set_queue_items(original_queue);
        w.set_duration_ms(original_duration);
        w.set_position_ms(before);
        w.set_play_view(PlayView::Stopped);
        w.invoke_select_style(false);
        w.set_page(Page::Library);
        w.set_library_tab(0);
        let before=w.get_liked_count();
        let data=Settings::path().unwrap().with_file_name("YourLibrary.json");
        std::fs::write(&data,r#"{"tracks":[{"track":"Сигнал","artist":"Луна","album":"Море","uri":"spotify:track:0123456789ABCDEFGHIJKL"}],"playlists":[{"name":"Ночь на море","items":[{"track":{"trackName":"Сигнал","artistName":"Луна","albumName":"Море","trackUri":"spotify:track:0123456789ABCDEFGHIJKL"}}]}]}"#).unwrap();
        w.invoke_show_import();
        capture("import",960,600);
        for _ in 0..2 {
            w.invoke_import_library(false,data.to_string_lossy().as_ref().into());
            wait(&||!w.get_import_busy());
            assert!(!w.get_import_failed(),"{}",w.get_import_message());
            assert_eq!(w.get_liked_count(),before+1);
            assert_eq!(w.get_playlists().iter().filter(|p|p.name=="Ночь на море").count(),1);
        }
        capture("import-done",1280,800);
        w.set_import_open(false);
        let list=w.get_playlists().iter().find(|p|p.name=="Ночь на море").unwrap();
        w.invoke_open(1,list.uri);
        wait(&||!w.get_page_loading() && w.get_page_tracks().row_count()==1);
        assert!(w.get_page_tracks().row_data(0).unwrap().liked);
        // The slow artist fixture advances synthetic page IDs. Run it after
        // all real catalog requests, including opening the imported playlist.
        artist_page(w, senders, &capture);
        check_sleeve(w, &wait);
        // A test never restarts the binary. Exercise the real config writer in
        // the isolated child process without opening Spotify or a web browser.
        w.invoke_switch_mode(1,"".into(),"".into(),"".into());
        wait(&||Settings::load().mode==tonearm_core::config::Mode::Spotify);
        assert!(!std::fs::read_to_string(Settings::path().unwrap()).unwrap().contains("mock-secret"));
        closing = Some(Instant::now());
        w.hide()
    })
    .unwrap();
    if std::env::var_os("TONEARM_FRAME_TIMES").is_some() {
        eprintln!("shutdown {:?}", closing.unwrap().elapsed());
    }
}

fn check_cancel_connection(
    w: &AppWindow,
    wait: &impl Fn(&dyn Fn() -> bool),
    cancel: impl FnOnce(&AppWindow),
) {
    use slint::platform::{Key, WindowEvent};
    use std::io::{Read, Write};
    use tonearm_core::catalog::navidrome;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let cfg = navidrome::settings(&address, "demo").unwrap();
    let id = navidrome::credential_id(&cfg);
    modes::store()
        .set(&id, &tonearm_core::Secret::new("original"))
        .unwrap();
    let begin = || {
        w.invoke_switch_mode(
            2,
            address.clone().into(),
            "demo".into(),
            "replacement".into(),
        );
        assert_eq!(w.get_mode_change(), ModeChange::Checking);
        let socket = Cell::new(None);
        wait(&|| {
            let Ok((conn, _)) = listener.accept() else {
                return false;
            };
            socket.set(Some(conn));
            true
        });
        let conn = socket.take().unwrap();
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let request = read_request(&conn).unwrap();
        assert!(request.starts_with("POST /rest/ping.view "));
        conn
    };

    // An unresponsive server must not hold the user in the picker.
    let mut stalled = begin();
    cancel(w);
    assert!(!w.get_mode_busy());
    assert!(w.get_modes_open());
    assert_eq!(stalled.read(&mut [0]).unwrap(), 0);

    // Retry immediately. Let a success arrive before Esc, but don't pump
    // pending UI callbacks until after the cancellation.
    let mut retry = begin();
    let body = r#"{"subsonic-response":{"status":"ok"}}"#;
    write!(
        retry,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    assert_eq!(retry.read(&mut [0]).unwrap(), 0);
    w.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    w.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    assert!(!w.get_modes_open());
    assert!(!w.get_mode_busy());
    w.invoke_show_modes();
    w.set_mode_target(2);
    w.invoke_switch_mode(
        2,
        "file:///wrong".into(),
        "demo".into(),
        "mock-secret".into(),
    );
    wait(&|| !w.get_mode_busy());
    assert!(!w.get_mode_error().is_empty());
    assert_eq!(
        modes::store().get(&id).unwrap().unwrap().expose(),
        "original"
    );
    assert_eq!(Settings::load().mode, tonearm_core::config::Mode::Free);
}

fn check_sleeve(w: &AppWindow, wait: &impl Fn(&dyn Fn() -> bool)) {
    const URL: &str = "https://yt3.googleusercontent.com/fixture=w120-h120-l90-rj";
    let size = ui_state::DECK_SIDE * 2;
    let large_url = tonearm_core::covers::larger_music_artwork(URL, size).unwrap();
    let large = art::cached_square(&large_url, size);
    let load = |url: &str, id: &str| {
        let thumb = art::cached_square(url, 120);
        let track = tonearm_player::TrackInfo {
            uri: id.into(),
            title: "Тест".into(),
            cover_url: Some(url.into()),
            ..Default::default()
        };
        ui_state::with(|st| {
            let _ = st.on_track(w, &track);
            st.on_cover(w, &CoverTarget::Deck(id.into()), &thumb);
        });
    };
    w.set_page(Page::Home);
    w.set_listening(false);
    platform::update_timers_and_animations();
    load(URL, "music:track:cover1");
    assert_eq!(w.get_track_image().size().width, 120);
    w.invoke_show_listening();
    wait(&|| w.get_track_image().size().width == size);
    load("sleeve:next", "music:track:cover2");
    ui_state::with(|st| st.on_cover(w, &CoverTarget::Sleeve(URL.into()), &large));
    assert_eq!(w.get_track_image().size().width, 120);
}

/// Local UI fixture based on a regression report. The generated images and
/// placeholder IDs are deliberately offline and are never shipped as results.
fn artist_results() -> tonearm_core::library::SearchResults {
    use tonearm_core::library::{CollectionKind, SearchResults, Tile, TrackItem};
    let artist = Tile {
        uri: "music:artist:UCfixture".into(),
        kind: CollectionKind::Artist,
        title: "Хаски".into(),
        subtitle: "Исполнитель".into(),
        image_url: Some("sleeve:electronic".into()),
    };
    let mut r = SearchResults::default();
    for (i, (title, album, jacket)) in [
        ("Божья коровка", "Божья коровка", "week"),
        ("Бог войны", "Хошхоног", "electronic"),
        ("Ветром Снегом Зноем", "Хошхоног", "electronic"),
        ("Панелька", "Любимые песни (воображаемых) людей", "hiphop"),
        ("Иуда", "Иуда", "techno"),
        ("Сказки", "Хошхоног", "electronic"),
    ]
    .into_iter()
    .enumerate()
    {
        let album_uri = format!("music:album:MPRE{jacket}");
        let image_url = Some(format!("sleeve:{jacket}"));
        r.tracks.push(TrackItem {
            title: title.into(),
            artists: artist.title.clone(),
            artist_uri: Some(artist.uri.clone()),
            album: album.into(),
            album_uri: Some(album_uri.clone()),
            duration_ms: 180_000 + i as u32 * 1000,
            uri: format!("music:track:fixture{i:04}"),
            image_url: image_url.clone(),
            playable: true,
            ..Default::default()
        });
        if !r.albums.iter().any(|a| a.uri == album_uri) {
            r.albums.push(Tile {
                uri: album_uri,
                kind: CollectionKind::Album,
                title: album.into(),
                subtitle: artist.title.clone(),
                image_url,
            });
        }
    }
    r.artists.push(artist);
    r
}

// Stage a slow artist request through the real UI event handler, then finish it
// without asking for a stream. The player command is inspected, not dispatched.
fn artist_page(w: &AppWindow, s: &Senders, capture: &dyn Fn(&str, u32, u32)) {
    use tonearm_core::library::{CollectionKind, PageHeader, PageRequest, Tile};
    let mut result = artist_results();
    let artist = result.artists.remove(0);
    let id = ui_state::with(|st| {
        let _ = st.open(
            w,
            PageRequest::Artist("music:artist:UCcancelled".into()),
            true,
        );
        st.page_requested();
        let _ = st.open(w, PageRequest::Artist(artist.uri.clone()), true);
        st.page_requested();
        st.page_id
    });
    let event = |e| apply_library(w, s, e);
    event(LibraryEvent::PageError {
        page_id: id - 1,
        message: "previous page".into(),
    });
    assert!(w.get_page_loading());
    assert!(w.get_page_error().is_empty());
    event(LibraryEvent::PageHeader {
        page_id: id,
        header: PageHeader {
            kind: artist.kind,
            title: artist.title,
            uri: artist.uri.clone(),
            byline: "YouTube Music".into(),
            byline_uri: None,
            total_tracks: None,
            year: None,
            image_url: artist.image_url,
        },
    });
    // The first eleven entries reproduce the short preview reported by the
    // user. The remaining rows stand in for later pages.
    let sample = result.tracks[0].clone();
    result.tracks.clear();
    result.albums.clear();
    for (i, (title, album, jacket, seconds)) in [
        ("Божья коровка", "Божья коровка", "week", 218),
        ("Ветром Снегом Зноем", "Партизан", "electronic", 251),
        (
            "Бит шатает голову",
            "Любимые песни (воображаемых) людей",
            "hiphop",
            232,
        ),
        (
            "Панелька",
            "Любимые песни (воображаемых) людей",
            "hiphop",
            207,
        ),
        ("Господин собака", "Автопортреты", "ambient", 267),
        ("Человек в Интернете", "Человек в Интернете", "pop", 269),
        ("Крот", "Автопортреты", "ambient", 204),
        ("Люцифер", "Люцифер", "house", 177),
        (
            "Мармелад",
            "Любимые песни (воображаемых) людей",
            "hiphop",
            261,
        ),
        ("Комната скомкана", "Хошхоног", "rock", 125),
        ("Владыка слов", "Хошхоног", "rock", 152),
    ]
    .into_iter()
    .enumerate()
    {
        let uri = format!("music:album:MPRE{jacket}");
        let mut track = sample.clone();
        track.title = title.into();
        track.uri = format!("music:track:fixture{i:04}");
        track.album = album.into();
        track.album_uri = Some(uri.clone());
        track.image_url = Some(format!("sleeve:{jacket}"));
        track.duration_ms = seconds * 1000;
        if !result.albums.iter().any(|a| a.uri == uri) {
            result.albums.push(Tile {
                kind: CollectionKind::Album,
                uri,
                title: album.into(),
                subtitle: if title == album {
                    "Сингл / EP"
                } else {
                    "Альбом"
                }
                .into(),
                image_url: track.image_url.clone(),
            });
        }
        result.tracks.push(track);
    }
    let release_count = result.albums.len();
    for i in 11..106 {
        let mut track = result.tracks[i % 11].clone();
        track.uri = format!("music:track:fixture{i:04}");
        track.title = match i {
            11 => "Бог войны".into(),
            12 => "Сказки".into(),
            13 => "Шансон".into(),
            14 => "Иуда".into(),
            _ => format!("Тестовый трек {i}"),
        };
        result.tracks.push(track);
    }
    let rest = result.tracks.split_off(11);
    event(LibraryEvent::PageTracks {
        page_id: id,
        tracks: result.tracks,
        done: false,
    });
    let mut tiles = result.albums;
    for (n, title) in [
        "Песни на вечер",
        "Хаски • главное",
        "В ритме города",
        "Громче",
        "Русский рэп",
    ]
    .iter()
    .enumerate()
    {
        tiles.push(Tile {
            title: (*title).into(),
            kind: CollectionKind::Playlist,
            uri: format!("music:playlist:VLPLtest{n}"),
            subtitle: if n == 0 {
                "Мой плейлист"
            } else {
                "YouTube Music"
            }
            .into(),
            image_url: Some(format!(
                "sleeve:{}",
                ["ambient", "electronic", "hiphop", "house", "rock"][n]
            )),
        });
    }
    event(LibraryEvent::PageTiles {
        page_id: id,
        tiles: tiles.clone(),
    });
    assert_eq!(w.get_page_tracks().row_count(), 11);
    assert_eq!(w.get_artist_lists().row_count(), 5);
    assert!(w.get_page_loading());
    capture("profile-loading", 960, 600);
    ui_state::with(|st| {
        let effects = st.play_row(w, 5);
        assert!(
            matches!(effects.as_slice(), [Effect::Player(PlayerCommand::PlayContext{items,start:5,..})] if items.len()==11)
        );
        let fx = st.on_library(
            w,
            LibraryEvent::PageTracks {
                page_id: id,
                tracks: rest,
                done: true,
            },
        );
        assert!(
            matches!(fx.as_slice(), [Effect::Player(PlayerCommand::ExtendContext {previous,items})] if previous.len()==11 && items.len()==106)
        );
    });
    assert_eq!(w.get_page_tracks().row_count(), 106);
    assert!(!w.get_page_loading());
    assert_eq!(w.get_page_tiles().row_count(), release_count);
    assert!(w.get_page_tiles().iter().all(|t| !t.has_image));
    capture("profile", 1280, 850);
    w.invoke_select_style(true);
    capture("glass-profile", 1280, 850);
    capture("glass-profile-tall", 1258, 1374);
    w.invoke_select_style(false);
    capture("profile-tall", 1258, 1374);
    w.set_coll_scroll(-3000.);
    capture("profile-deep", 1280, 800);
    w.set_coll_scroll(0.);
    w.set_page_filter("105".into());
    w.invoke_page_filter_edited("105".into());
    assert_eq!(w.get_page_tracks().row_count(), 1);
    assert_eq!(
        w.get_page_tracks().row_data(0).unwrap().title,
        "Тестовый трек 105"
    );
    w.set_page_filter("".into());
    w.invoke_page_filter_edited("".into());
    w.set_artist_tab(1);
    capture("profile-releases", 1280, 850);
    w.set_artist_tab(2);
    capture("profile-lists", 1280, 850);
    w.invoke_select_style(true);
    capture("glass-lists", 1280, 850);
    w.invoke_select_style(false);
    capture("profile-lists-small", 960, 600);
    w.set_artist_filter("ХАСКИ".into());
    w.invoke_artist_filter_edited("ХАСКИ".into());
    assert_eq!(w.get_artist_matches().row_count(), 1);
    assert_eq!(
        w.get_artist_matches().row_data(0).unwrap().uri,
        "music:playlist:VLPLtest1"
    );
    w.set_artist_filter("".into());
    w.invoke_artist_filter_edited("".into());
    if std::env::var_os("TONEARM_SCREENSHOTS").is_some() {
        assert!(w.get_artist_lists().row_data(0).unwrap().has_image);
        assert!(w.get_page_tiles().row_data(0).unwrap().has_image);
    }
    for i in 0..250 {
        let mut group = tiles[0].clone();
        group.title = format!("Тестовый релиз {i}");
        group.uri = format!("music:album:MPREfixture{i}");
        tiles.push(group);
    }
    event(LibraryEvent::PageTiles { page_id: id, tiles });
    w.set_artist_tab(1);
    capture("profile-many", 1280, 850);
    w.invoke_select_style(true);
    capture("glass-many", 1280, 850);
    w.invoke_select_style(false);
    assert!(
        !w.get_page_tiles()
            .row_data(release_count + 249)
            .unwrap()
            .has_image
    );
    w.set_artist_scroll(-1650.);
    capture("profile-scrolled", 1280, 850);
    if std::env::var_os("TONEARM_SCREENSHOTS").is_some() {
        assert!(
            w.get_page_tiles()
                .iter()
                .skip(25)
                .take(30)
                .any(|t| t.has_image)
        );
        assert!(
            !w.get_page_tiles()
                .row_data(release_count + 249)
                .unwrap()
                .has_image
        );
    }
    w.set_artist_scroll(0.);
    event(LibraryEvent::PageError {
        page_id: id,
        message: "Часть музыки не загрузилась".into(),
    });
    w.set_artist_tab(0);
    capture("profile-retry", 960, 600);
    assert_eq!(w.get_page_tracks().row_count(), 106);
}

/// Deliver partial and stale snapshots without sending a query online.
fn check_everywhere(w: &AppWindow, senders: &Senders, capture: &impl Fn(&str, u32, u32)) {
    use tonearm_core::catalog::{
        Action,
        everywhere::{Overview, Progress},
    };
    let id_for = |q: &str| {
        w.set_search_query(q.into());
        let effects = ui_state::with(|st| st.search_edited(w, q));
        let [Effect::Search(LibraryCommand::Catalog(Action::SearchAll { id, .. }))] =
            effects.as_slice()
        else {
            panic!("expected unified search")
        };
        *id
    };
    let old = id_for("хас");
    let id = id_for("хаски");
    let mut page = Overview {
        id,
        results: artist_results(),
        files: Progress::Done,
        music: Progress::Done,
        audius: Progress::Pending,
    };
    apply_library(w, senders, LibraryEvent::Everywhere(page.clone()));
    assert!(!w.get_search_hint().is_empty());
    let first = page.results.tracks[0].clone();
    w.invoke_row_options(1, 0);
    page.results.tracks.swap(0, 1);
    page.audius = Progress::Failed;
    apply_library(w, senders, LibraryEvent::Everywhere(page.clone()));
    assert_eq!(ui_state::with(|st| st.item_at(3, 0)), Some(first));
    assert!(w.get_search_hint().is_empty() && w.get_retry_sources());
    page.id = old;
    page.results = Default::default();
    apply_library(w, senders, LibraryEvent::Everywhere(page));
    assert_eq!(
        w.get_search_tracks().row_data(0).unwrap().provider,
        "YouTube Music"
    );
    assert_eq!(w.get_best_provider(), "YouTube Music");
    capture("everywhere-small", 960, 600);
    capture("everywhere", 1280, 800);
    w.set_search_query("".into());
    w.invoke_search_edited("".into());
}

fn read_request(conn: &std::net::TcpStream) -> Option<String> {
    use std::io::{BufRead, Read};
    let mut reader = std::io::BufReader::new(conn);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut size = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some(len) = line.strip_prefix("content-length: ") {
            size = len.trim().parse::<usize>().ok()?;
        }
    }
    if size > 4096 {
        return None;
    }
    reader.read_exact(&mut vec![0; size]).ok()?;
    Some(first)
}

/// An isolated Navidrome fixture. No credentials touch the desktop keyring.
fn mock_navidrome() {
    use std::io::Write;
    use tonearm_core::catalog::navidrome;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut settings = Settings::load();
    settings.mode = tonearm_core::config::Mode::Navidrome;
    settings.navidrome = navidrome::settings(
        &format!("http://{}", listener.local_addr().unwrap()),
        "guest",
    )
    .unwrap();
    modes::store()
        .set(
            &navidrome::credential_id(&settings.navidrome),
            &tonearm_core::Secret::new("mock"),
        )
        .unwrap();
    settings.save().unwrap();
    std::thread::spawn(move || {
        let mut scanned = false;
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { break };
            let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
            let Some(first) = read_request(&conn) else {
                continue;
            };
            let (kind, bytes): (&str, &[u8]) = if first.contains("getCoverArt.view") {
                ("image/png", include_bytes!("../../../assets/icon-256.png"))
            } else if first.contains("stream.view") {
                (
                    "audio/mpeg",
                    include_bytes!("../../core/tests/audio/short.mp3"),
                )
            } else if first.contains("search3.view") && scanned {
                ("application/json",r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[{"id":"s1","title":"Маяк","artist":"Лунный свет","artistId":"r","album":"Берег","albumId":"a","coverArt":"test","duration":1.5},{"id":"s2","title":"Маяк в тумане","starred":"2026-01-01","artist":"Лунный свет","artistId":"r","album":"Берег","albumId":"a","duration":1.5}]}}}"#.as_bytes())
            } else if first.contains("search3.view") {
                scanned = true;
                ("application/json",r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[{"id":"s1","title":"Маяк","artist":"Лунный свет","artistId":"r","album":"Берег","albumId":"a","coverArt":"test","duration":1.5}]}}}"#.as_bytes())
            } else {
                (
                    "application/json",
                    br#"{"subsonic-response":{"status":"ok"}}"#,
                )
            };
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = conn.write_all(bytes);
        }
    });
}

/// One real collection on disk, four service lifetimes. No account session
/// or desktop secrets are used, including in the Spotify branch.
#[test]
fn shared_library_across_modes() {
    use tonearm_core::catalog::{
        self, Action,
        unified::{self, Source},
    };
    use tonearm_core::library::TrackItem;
    if std::env::var_os("TONEARM_ISOLATED_LIBRARY_TEST").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "headless::shared_library_across_modes",
                "--nocapture",
            ])
            .env("TONEARM_ISOLATED_LIBRARY_TEST", "1")
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_CACHE_HOME", dir.path())
            .env("HOME", dir.path())
            .env_remove("TONEARM_UI_PREVIEW")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        mock_navidrome();
        let server = modes::startup(&Settings::load()).server.unwrap();
        let (_sessions, rx) = watch::channel(None);
        let path = Settings::path().unwrap().with_file_name("mix.csv");
        std::fs::write(&path, "Title,Artist,Album\nМаяк,Лунный свет,Берег\n").unwrap();
        let mut saved = String::new();
        for (i, mode) in [
            None,
            Some(Source::Spotify(rx)),
            Some(Source::Navidrome(server.clone())),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let (send, commands) = mpsc::channel(16);
            let (events, mut recv) = mpsc::channel(64);
            let job = match mode {
                Some(source) => tokio::spawn(unified::run(commands, events, source)),
                None => tokio::spawn(catalog::run(commands, events, vec![])),
            };
            macro_rules! read {
                () => {
                    tokio::time::timeout(Duration::from_secs(5), recv.recv())
                        .await
                        .unwrap()
                        .unwrap()
                };
            }
            if i == 0 {
                let b = catalog::import::files(vec![path.clone()]).unwrap();
                send.send(LibraryCommand::Catalog(Action::Merge(Box::new(b))))
                    .await
                    .unwrap();
                while !matches!(read!(), LibraryEvent::ImportFinished(Ok(_))) {}
                send.send(LibraryCommand::Catalog(Action::Favorite(
                    Box::new(TrackItem {
                        uri: "spotify:track:0123456789ABCDEFGHIJKL".into(),
                        title: "Сигнал".into(),
                        artists: "Луна".into(),
                        playable: true,
                        ..Default::default()
                    }),
                    true,
                )))
                .await
                .unwrap();
                while !matches!(read!(), LibraryEvent::Saved { saved: true, .. }) {}
            } else {
                let mut ready = false;
                while !ready {
                    match read!() {
                        LibraryEvent::Playlists(l) => {
                            assert_eq!(l.len(), 2);
                            assert_eq!(l[1].name, "mix");
                            assert_eq!(l[1].uri, saved);
                        }
                        LibraryEvent::Catalog(s) => {
                            assert_eq!(s.favorites, ["spotify:track:0123456789ABCDEFGHIJKL"]);
                            ready = true;
                        }
                        LibraryEvent::Error(message) => panic!("{message}"),
                        _ => {}
                    }
                }
            }
            if i == 0 {
                saved = "mix:1".into();
            }
            for req in [PageRequest::Liked, PageRequest::Playlist(saved.clone())] {
                let liked = req == PageRequest::Liked;
                send.send(LibraryCommand::Open(req)).await.unwrap();
                loop {
                    match read!() {
                        LibraryEvent::PageTracks { tracks, .. } => {
                            assert_eq!(tracks.len(), 1);
                            assert_eq!(tracks[0].title, if liked { "Сигнал" } else { "Маяк" });
                            break;
                        }
                        LibraryEvent::PageError { message, .. } => panic!("{message}"),
                        _ => {}
                    }
                }
            }
            send.send(LibraryCommand::Catalog(Action::Shutdown))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), job)
                .await
                .unwrap()
                .unwrap();
        }
    });
}
