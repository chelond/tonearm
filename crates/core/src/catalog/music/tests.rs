use super::*;

fn run(text: &str, browse_id: &str) -> Value {
    json!({"text":text,"navigationEndpoint":{"browseEndpoint":{"browseId":browse_id}}})
}
fn song() -> Value {
    json!({"musicResponsiveListItemRenderer":{
        "playlistItemData":{"videoId":"_abcde12345"},
        "flexColumns":[
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Божья коровка"}]}}},
            {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[run("Хаски","UC123"),{"text":" • "},run("Панелька","MPRE456"),{"text":" • "},{"text":"3:02"}]}}}
        ],
        "thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"width":128,"url":"https://lh3.googleusercontent.com/cover"}]}}}
    }})
}

#[test]
fn artist_portrait_discography_and_songs() {
    let tracks = json!({"contents":[song(),song(),null]});
    let all = json!({"contents":[{"musicCardShelfRenderer":{
        "title":{"runs":[run("Хаски","UC123")]},
        "thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"width":300,"url":"https://yt3.ggpht.com/artist"}]}}}
    }}]});
    let mut r = parse::search(&tracks, true);
    r.extend(parse::search(&all, false));
    complete(&mut r, "хаски");
    assert_eq!(r.tracks.len(), 1);
    assert_eq!(r.tracks[0].title, "Божья коровка");
    assert_eq!(r.tracks[0].duration_ms, 182_000);
    assert_eq!(r.tracks[0].artists, "Хаски");
    assert_eq!(r.albums.len(), 1);
    assert_eq!(r.artists.len(), 1);
    let artist = r.best("хаски").unwrap();
    assert_eq!(artist.uri, "music:artist:UC123");
    assert_eq!(
        artist.image_url.as_deref(),
        Some("https://yt3.ggpht.com/artist")
    );
    let data = json!({"contents":{"musicShelfRenderer":{"contents":[song()]}}});
    let items = shelves::read(&data, shelves::Scope::Songs, &mut r.albums[0]).tracks;
    assert_eq!(items[0].album_uri, r.tracks[0].album_uri);
}

#[test]
fn links_and_radio_accept_only_public_video_ids() {
    let data = json!({"playlistPanelVideoRenderer":{
        "title":{"runs":[{"text":"Трек"}]},"videoId":"_abcde12345",
        "shortBylineText":{"runs":[{"text":"Артист"}]},
        "lengthText":{"runs":[{"text":"1:05:07"}]}
    }});
    let r = parse::radio(&data);
    assert_eq!(track_id(&r[0].uri), Some("_abcde12345"));
    assert_eq!(r[0].duration_ms, 3_907_000);
    assert_eq!(
        link("https://music.youtube.com/watch?v=_abcde12345&list=ignored")
            .unwrap()
            .as_deref(),
        Some("_abcde12345")
    );
    for bad in [
        "https://evil.com/watch?v=_abcde12345",
        "file:///tmp/song.mp3",
        "/home/name/music",
        "https://youtu.be/bad",
    ] {
        assert!(link(bad).is_err());
    }
    assert!(track_id("music:track:../../../ls").is_none());
    assert!(link("artist - song").unwrap().is_none());
    assert!(!crate::covers::music_host(
        "https://i.ytimg.com.host.test/path"
    ));
}

#[tokio::test]
#[ignore = "requires internet access to YouTube Music"]
async fn public_music_search_live() {
    let music = Music::new();
    let results = music.search("хаски").await.unwrap();
    assert!(!results.tracks.is_empty());
    assert!(!results.artists.is_empty());
    assert!(results.tracks.iter().any(|t| {
        let artist = t.artists.to_lowercase();
        artist.contains("хаски") || artist.contains("husky")
    }));
    let artist = results
        .artists
        .iter()
        .find(|t| matches!(t.title.to_lowercase().as_str(), "хаски" | "husky"))
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let mut feed = crate::catalog::PageFeed::new(1, &tx, vec![]);
    let page = music.page(&artist.uri, None, &mut feed).await.unwrap();
    let hits = results
        .tracks
        .iter()
        .filter(|t| t.artist_uri.as_ref() == Some(&artist.uri))
        .count();
    let albums = page
        .tiles
        .iter()
        .filter(|t| t.kind == CollectionKind::Album)
        .count();
    eprintln!(
        "{}: {hits} search hits, {} songs, {albums} releases, {} playlists",
        artist.title,
        page.tracks.len(),
        page.tiles.len() - albums
    );
    assert!(page.tracks.len() > hits);
    assert!(albums > 0);
    feed.finish(page).await;
    drop(tx);
    drain.await.unwrap();
}

#[tokio::test]
async fn songs_survive_secondary_timeouts_and_general_search_excludes_clips() {
    let tracks = json!({"contents":[song()]});
    let music = search_shelves(std::future::ready(Ok(tracks)), std::future::pending());
    let r = tokio::time::timeout(Duration::from_secs(2), music)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.tracks[0].title, "Божья коровка");
    let mut clip = song();
    let row = &mut clip["musicResponsiveListItemRenderer"];
    row["playlistItemData"]["videoId"] = json!("00000000001");
    row["navigationEndpoint"] = json!({"watchEndpoint":{"watchEndpointMusicSupportedConfigs":{
        "watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}
    }}});
    let mut video = song();
    let row = &mut video["musicResponsiveListItemRenderer"];
    row["playlistItemData"]["videoId"] = json!("00000000002");
    row["subtitle"] = json!({"runs":[{"text":"Видео"}]});
    let r = search_shelves(
        std::future::ready(Err("fail".into())),
        std::future::ready(Ok(json!({"contents":[video,clip,song()]}))),
    )
    .await
    .unwrap();
    assert_eq!(r.tracks.len(), 1);
    assert_eq!(r.tracks[0].uri, "music:track:_abcde12345");
    assert!(
        search_shelves(
            std::future::ready(Err("offline".into())),
            std::future::ready(Err("offline".into()))
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn cached_artist_songs_are_ready_for_preview() {
    let music = Music::new();
    let mut r = parse::search(&song(), true);
    for i in 1..8 {
        let mut t = r.tracks[0].clone();
        t.uri = format!("music:track:fixture{i:04}");
        t.title = format!("Песня {i}");
        if i == 7 {
            t.artist_uri = Some("music:artist:UCsomebodyelse".into());
        }
        r.tracks.push(t);
    }
    complete(&mut r, "Хаски");
    music.remember(&r.tracks, r.artists.iter().cloned());
    music.recent.lock().unwrap().keep("Хаски", &r);
    let search = music.search("хаски").await.unwrap();
    assert_eq!(search, r);
    let mut cache = music.recent.lock().unwrap();
    let preview = cache.artist_songs(&r.artists[0]);
    assert_eq!(preview.len(), 7);
    assert_eq!(preview[0].title, "Божья коровка");
    cache.queries[0].1 -= Duration::from_secs(200);
    assert!(cache.lookup("ХАСКИ").is_none());
    for i in 0..15 {
        cache.keep(&format!("Song {i}"), &r);
    }
    assert_eq!(cache.queries.len(), 10);
    assert!(cache.lookup("Song 0").is_none());
}

// Responses follow the public WEB_REMIX layouts. No login, live requests or
// stored user data are required for the artist and playlist regression tests.
fn song_row(i: usize) -> Value {
    let mut row = song();
    let v = &mut row["musicResponsiveListItemRenderer"];
    v["playlistItemData"]["videoId"] = json!(format!("test{i:07}"));
    v["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
        json!(format!("Песня {i}"));
    row
}

fn card(title: &str, key: &str) -> Value {
    json!({"musicTwoRowItemRenderer":{
        "title":{"runs":[run(title, key)]},
        "subtitle":{"runs":[{"text":"Альбом"},{"text":" • "},{"text":"2026"}]}
    }})
}

fn playlist(rows: Vec<Value>) -> Value {
    json!({"contents":{"twoColumnBrowseResultsRenderer":{
        "secondaryContents":{"sectionListRenderer":{"contents":[
            {"musicPlaylistShelfRenderer":{"contents":rows}},
            {"musicCarouselShelfRenderer":{"contents":[song_row(900)]}}
        ]}}
    }}})
}

fn next(token: &str) -> Value {
    json!({"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":token}}}})
}

fn continued(rows: Vec<Value>) -> Value {
    json!({"onResponseReceivedActions":[{"appendContinuationItemsAction":{"continuationItems":rows}}]})
}

fn fixture_profile() -> Value {
    let mut songs_link = run("Песни", "VLPLsongs");
    songs_link["navigationEndpoint"]["browseEndpoint"]["params"] = json!("songs-params");
    let mut all = run("Альбомы", "UC123");
    all["navigationEndpoint"]["browseEndpoint"]["params"] = json!("all-albums");
    json!({
        "header":{"musicImmersiveHeaderRenderer":{"title":{"runs":[{"text":"Хаски"}]}}},
        "contents":{"singleColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{"content":{
            "sectionListRenderer":{"contents":[
                {"musicShelfRenderer":{"title":{"runs":[songs_link]},"contents":[song_row(0), song_row(11)]}},
                {"musicCarouselShelfRenderer":{
                    "header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[all]}}},
                    "contents":[card("Панелька","MPRE456")]
                }},
                {"musicCarouselShelfRenderer":{
                    "header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Синглы и мини-альбомы"}]}}},
                    "contents":[card("Сингл","MPREsingle")]
                }},
                {"musicCarouselShelfRenderer":{"contents":[card("Выбор артиста","VLPLmix")]}},
                {"musicCarouselShelfRenderer":{"contents":[card("Другой","UCstranger")]}},
                {"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{
                    "title":{"runs":[{"text":"Клипы"}]}}},"contents":[song_row(500)]}}
            ]}
        }}}]}}
    })
}

#[derive(Default)]
struct Fixture {
    calls: Mutex<Vec<String>>,
    fail: std::sync::atomic::AtomicBool,
}

impl ReadMusic for Fixture {
    async fn fetch(
        &self,
        method: &str,
        body: Value,
        legacy: Option<&str>,
    ) -> Result<Value, String> {
        assert_eq!(method, "browse");
        let key = body["browseId"]
            .as_str()
            .or_else(|| body["continuation"].as_str())
            .unwrap();
        let is_failed = self.fail.load(std::sync::atomic::Ordering::Relaxed);
        self.calls.lock().unwrap().push(key.to_owned());
        Ok(match key {
            "UC123" if legacy.is_some() => {
                assert_eq!(legacy, Some("grid+/="));
                assert_eq!(body["params"], "all-albums");
                json!({"continuationContents":{"gridContinuation":{"items":[card("Ранний","MPREold")]}}})
            }
            "UC123" if body.get("params").is_some() => {
                assert_eq!(body["params"], "all-albums");
                json!({"contents":{"gridRenderer":{"items":[card("Панелька","MPRE456"),card("Новый","MPREnew")],
                    "continuations":[{"nextContinuationData":{"continuation":"grid+/="}}]}}})
            }
            "UC123" => fixture_profile(),
            "VLPLsongs" => {
                assert_eq!(body["params"], "songs-params");
                let mut rows: Vec<_> = (0..100).map(song_row).collect();
                rows.push(next("part2"));
                playlist(rows)
            }
            "part2" if is_failed => return Err("нет сети".into()),
            "part2" => continued(vec![
                song_row(99),
                song_row(100),
                json!({
                    "continuationItemRenderer":{"continuationEndpoint":{"commandExecutorCommand":{
                        "commands":[{},{"continuationCommand":{"token":"part3"}}]
                    }}}
                }),
            ]),
            "part3" => continued(vec![song_row(101)]),
            "MPRE456" => playlist(vec![song_row(1), song_row(102)]),
            "MPREnew" => playlist(vec![song_row(103)]),
            "MPREold" => playlist(vec![song_row(104)]),
            "MPREsingle" => playlist(vec![song_row(105)]),
            "VLPLmix" => playlist(vec![song_row(15), next("mix2")]),
            "mix2" => continued(vec![song_row(16), song_row(17)]),
            "VLcycle" => playlist(vec![song_row(2), next("cycle")]),
            "cycle" => continued(vec![song_row(3), next("cycle")]),
            _ => panic!("unexpected source: {body:?}"),
        })
    }
}

fn fake_music() -> Music<Fixture> {
    Music {
        client: Fixture::default(),
        recent: Arc::default(),
    }
}

#[tokio::test]
async fn eleven_search_hits_do_not_replace_the_artist_discography() {
    use crate::catalog::{Event, PageFeed};
    let music = fake_music();
    let songs = (0..11).map(song_row).collect::<Vec<_>>();
    let mut hits = parse::search(&json!({"contents":songs}), true);
    complete(&mut hits, "хаски");
    assert_eq!(hits.tracks.len(), 11);
    music.remember(&hits.tracks, hits.artists.iter().cloned());
    music.recent.lock().unwrap().keep("хаски", &hits);

    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut feed = PageFeed::new(1, &tx, Vec::new());
    let page = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    assert!(!page.incomplete);
    assert_eq!(page.tracks.len(), 106);
    assert_eq!(page.header.total_tracks, Some(106));
    let ids = page
        .tracks
        .iter()
        .map(|t| t.uri.clone())
        .collect::<HashSet<_>>();
    assert_eq!(
        ids,
        (0..106)
            .map(|i| format!("music:track:test{i:07}"))
            .collect()
    );
    assert_eq!(
        page.tiles
            .iter()
            .filter(|t| t.kind == CollectionKind::Album)
            .count(),
        4
    );
    assert_eq!(
        page.tiles
            .iter()
            .filter(|t| t.kind == CollectionKind::Playlist)
            .count(),
        1
    );
    assert_eq!(
        page.tiles
            .iter()
            .find(|t| t.title == "Сингл")
            .unwrap()
            .subtitle,
        "Сингл / EP · 2026"
    );
    assert_eq!(page.tiles.len(), 5);
    feed.finish(page).await;
    let mut streamed = Vec::new();
    let mut finished = false;
    while let Ok(event) = rx.try_recv() {
        if let Event::PageTracks {
            page_id,
            tracks,
            done,
        } = event
        {
            assert_eq!(page_id, 1);
            if streamed.is_empty() {
                assert_eq!(tracks.len(), 11);
                assert!(!done);
            }
            assert!(!finished);
            finished = done;
            streamed.extend(tracks);
        }
    }
    assert!(finished);
    assert_eq!(streamed.len(), 106);
    let calls = music.client.calls.lock().unwrap().len();
    let mut feed = PageFeed::new(2, &tx, Vec::new());
    let artist = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    assert_eq!(artist.tracks, streamed);
    let album = music
        .page("music:album:MPREold", None, &mut feed)
        .await
        .unwrap();
    assert_eq!(album.tracks[0].title, "Песня 104");
    assert_eq!(
        music.client.calls.lock().unwrap().len(),
        calls,
        "reuse the artist and releases"
    );
    let mix = music
        .page("music:playlist:VLPLmix", None, &mut feed)
        .await
        .unwrap();
    assert_eq!(mix.header.title, "Выбор артиста");
    assert_eq!(mix.tracks.len(), 3);
    assert_eq!(mix.tracks[2].title, "Песня 17");
    assert!(
        music
            .page("music:artist:../bad", None, &mut feed)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn broken_continuations_keep_the_playable_part_and_allow_retry() {
    use crate::catalog::{Event, PageFeed};
    let music = fake_music();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut feed = PageFeed::new(1, &tx, Vec::new());
    music
        .client
        .fail
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let page = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    assert!(page.incomplete);
    assert_eq!(page.tracks.len(), 104);
    feed.finish(page).await;
    let mut last = None;
    while let Ok(event) = rx.try_recv() {
        last = Some(event);
    }
    assert!(matches!(last, Some(Event::PageError { page_id: 1, .. })));
    music
        .client
        .fail
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let mut feed = PageFeed::new(2, &tx, Vec::new());
    let page = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    assert_eq!(page.tracks.len(), 106);
    assert!(!page.incomplete);

    let page = music
        .page("music:playlist:VLcycle", None, &mut feed)
        .await
        .unwrap();
    assert!(page.incomplete);
    assert_eq!(page.tracks.len(), 2);
    assert_eq!(
        music
            .client
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|k| *k == "cycle")
            .count(),
        1
    );
}

#[test]
fn album_header_and_overlay_only_tracks() {
    let mut row = song_row(1);
    let item = &mut row["musicResponsiveListItemRenderer"];
    item["playlistItemData"] = Value::Null;
    item["flexColumns"][1] = Value::Null;
    item["overlay"] = json!({"musicItemThumbnailOverlayRenderer":{"content":{"musicPlayButtonRenderer":{
        "playNavigationEndpoint":{"watchEndpoint":{"videoId":"abc123xyz__"}}
    }}}});
    item["fixedColumns"] = json!([{"musicResponsiveListItemFixedColumnRenderer":{
        "text":{"simpleText":"3:18"}
    }}]);
    let mut data = playlist(vec![row]);
    data["contents"]["twoColumnBrowseResultsRenderer"]["tabs"] = json!([{
        "tabRenderer":{"content":{"sectionListRenderer":{"contents":[{"musicResponsiveHeaderRenderer":{
            "title":{"runs":[{"text":"Тихий свет"}]},
            "subtitle":{"runs":[{"text":"Альбом"},{"text":"2021"}]},
            "straplineTextOne":{"runs":[run("Луна","UC123")]}
        }}]}}}
    }]);
    let mut album = Tile {
        uri: "music:album:MPRE123".into(),
        kind: CollectionKind::Album,
        title: "Альбом".into(),
        subtitle: "YouTube Music".into(),
        image_url: None,
    };
    let shelf = shelves::read(&data, shelves::Scope::Songs, &mut album);
    assert_eq!(shelf.tracks.len(), 1);
    assert_eq!(shelf.year, Some(2021));
    let song = &shelf.tracks[0];
    assert_eq!(song.title, "Песня 1");
    assert_eq!(song.artists, "Луна");
    assert_eq!(song.artist_uri.as_deref(), Some("music:artist:UC123"));
    assert_eq!(song.uri, "music:track:abc123xyz__");
    assert_eq!(song.album, "Тихий свет");
    assert_eq!(song.duration_ms, 198_000);
}

#[tokio::test]
async fn artist_without_a_playlist_section_gets_only_named_playlists() {
    struct PublicLists;
    impl ReadMusic for PublicLists {
        async fn fetch(&self, method: &str, body: Value, _: Option<&str>) -> Result<Value, String> {
            if method == "browse" {
                assert_eq!(body["browseId"], "UC123");
                return Ok(json!({
                    "header": {"musicImmersiveHeaderRenderer":{"title":{"runs":[{"text":"Хаски"}]}}},
                    "contents":{"twoColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{"content":{
                        "sectionListRenderer":{"contents":[{"musicShelfRenderer":{"contents":[song_row(1)]}}]}
                    }}}]}}
                }));
            }
            assert_eq!(method, "search");
            assert_eq!(body["query"], "Хаски");
            assert!(body.get("params").is_some());
            Ok(
                json!({"contents":[card("НЕХАСКИ", "VLwrong"), card("Рэп — Хаски!", "VLcorrect"),
                card("Треки других артистов", "VLother"),card("Рэп — Хаски!", "VLcorrect")]}),
            )
        }
    }
    let music = Music {
        client: PublicLists,
        recent: Arc::default(),
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut feed = crate::catalog::PageFeed::new(1, &tx, vec![]);
    let page = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    let lists: Vec<_> = page
        .tiles
        .iter()
        .filter(|t| t.kind == CollectionKind::Playlist)
        .collect();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].uri, "music:playlist:VLcorrect");
    assert_eq!(page.tracks.len(), 1);
}

#[tokio::test]
async fn a_missing_profile_never_turns_cached_search_into_a_complete_page() {
    struct Empty;
    impl ReadMusic for Empty {
        async fn fetch(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, String> {
            assert_eq!(method, "browse");
            Ok(json!({"error":{"message":"unavailable"}}))
        }
    }
    let music = Music {
        client: Empty,
        recent: Arc::default(),
    };
    let mut r = parse::search(&song(), true);
    complete(&mut r, "Хаски");
    music.remember(&r.tracks, r.artists.iter().cloned());
    music.recent.lock().unwrap().keep("Хаски", &r);
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut feed = crate::catalog::PageFeed::new(1, &tx, vec![]);
    let page = music
        .page("music:artist:UC123", None, &mut feed)
        .await
        .unwrap();
    assert!(page.incomplete);
    assert_eq!(page.tracks.len(), 1);
    assert!(music.recent.lock().unwrap().pages.is_empty());
}
