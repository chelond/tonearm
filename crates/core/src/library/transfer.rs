use super::*;
use crate::catalog::import::Batch;

// Use the active session and the same pagination and permissions as the
// native browser. A private channel keeps progress out of the playing page.
async fn collect(session: &Session, req: PageRequest) -> Result<Vec<TrackItem>, String> {
    let (tx, mut rx) = mpsc::channel(4);
    let load = async move { load_page(session, 0, req, &tx).await };
    let read = async move {
        let mut rows = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let LibraryEvent::PageTracks { tracks, done, .. } = ev {
                rows.extend(tracks);
                if rows.len() > 100_000 {
                    return Err("Слишком много треков".to_string());
                }
                if done {
                    break;
                }
            }
        }
        Ok(rows)
    };
    let (status, rows) = tokio::join!(load, read);
    status?;
    rows
}

pub(crate) async fn import_spotify(session: &Session) -> Result<Batch, String> {
    let mut batch = Batch::default();
    let favorites = collect(session, PageRequest::Liked).await;
    let lists = if webtoken::has_own_client_id() {
        WebApi::new(SessionHttp::new(session.clone()))
            .my_playlists()
            .await
            .map_err(|e| e.to_string())
    } else {
        internal::playlists(session)
            .await
            .map_err(|e| e.to_string())
    };
    if favorites.is_err() && lists.is_err() {
        return Err(
            "Не удалось прочитать Spotify. Проверьте вход или выберите выгрузку ZIP.".into(),
        );
    }
    match favorites {
        Ok(v) => batch.favorites = v,
        Err(_) => batch.skipped += 1,
    }
    match lists {
        Ok(lists) => {
            for l in lists {
                match collect(session, PageRequest::Playlist(l.uri.clone())).await {
                    Ok(tracks) => batch.list(l.uri, &l.name, tracks)?,
                    Err(_) => batch.skipped += 1,
                }
            }
        }
        Err(_) => batch.skipped += 1,
    }
    Ok(batch)
}

pub async fn recording(
    session: &Session,
    title: &str,
    artist: &str,
    duration: u32,
) -> Option<TrackItem> {
    let query = crate::catalog::replacement::query(title, artist)?;
    let results = if webtoken::has_own_client_id() {
        WebApi::new(SessionHttp::new(session.clone()))
            .search(&query, &[SearchKind::Track], 0)
            .await
            .ok()?
    } else {
        internal::search(session, &query).await.ok()?
    };
    crate::catalog::replacement::matching(&results.tracks, title, artist, duration).cloned()
}
