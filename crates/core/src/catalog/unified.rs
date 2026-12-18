//! The local service is the single writer for collection.json. Connected
//! services supply search, playback metadata and a separate read-only browser.
use super::{Action, Command, Event, PageRequest, navidrome};
use crate::Session;
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub enum Source {
    Spotify(watch::Receiver<Option<Session>>),
    Navidrome(navidrome::Client),
}

impl Source {
    pub async fn import(&self) -> Result<super::import::Batch, String> {
        match self {
            Self::Spotify(sessions) => {
                let session = sessions
                    .borrow()
                    .clone()
                    .ok_or("Сначала войдите в Spotify.")?;
                crate::library::import_spotify(&session).await
            }
            Self::Navidrome(client) => client.import().await,
        }
    }

    fn owns(&self, uri: &str) -> bool {
        match self {
            Self::Spotify(_) => uri.starts_with("spotify:"),
            Self::Navidrome(_) => uri.starts_with("nav:"),
        }
    }

    fn remote(&self, cmd: &Command) -> bool {
        match cmd {
            Command::Catalog(_) | Command::Open(PageRequest::Liked) => false,
            Command::Open(
                PageRequest::Album(uri) | PageRequest::Artist(uri) | PageRequest::Playlist(uri),
            )
            | Command::TrackMeta(uri)
            | Command::Radio { uri, .. }
            | Command::Lyrics { uri, .. } => self.owns(uri),
            _ => true,
        }
    }
}

#[derive(Default)]
struct Pages {
    last: [u64; 2],
    total: u64,
    active: usize,
}

impl Pages {
    fn opened(&mut self, source: usize) {
        self.last[source] += 1;
        self.total += 1;
        self.active = source;
    }
    // Both services number pages from 1. Only the current request may
    // update the view, even when both services have used the same number.
    fn translate(&self, source: usize, event: &mut Event) -> bool {
        let id = match event {
            Event::PageHeader { page_id, .. }
            | Event::PageImage { page_id, .. }
            | Event::PageTracks { page_id, .. }
            | Event::PageTiles { page_id, .. }
            | Event::PageError { page_id, .. } => page_id,
            _ => return true,
        };
        if source != self.active || *id != self.last[source] {
            return false;
        }
        *id = self.total;
        true
    }
}

pub async fn run(
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    source: Source,
) {
    let (local, queue) = mpsc::channel(128);
    let (out, mut collection) = mpsc::channel(64);
    let writer = tokio::spawn(super::run(queue, out, Vec::new()));
    let (remote, queue) = mpsc::channel(128);
    let (out, mut service) = mpsc::channel(64);
    let provider = match source.clone() {
        Source::Spotify(rx) => tokio::spawn(crate::library::run(queue, out, rx)),
        Source::Navidrome(client) => tokio::spawn(navidrome::run(client, queue, out)),
    };
    let mut pages = Pages::default();
    let mut remote_liked = 0;
    let mut lists = Vec::new();
    loop {
        let (i, mut event) = tokio::select! {
            cmd=commands.recv()=>{
                let Some(cmd)=cmd else{break};
                match &cmd{
                    Command::Catalog(Action::Shutdown)=>break,
                    Command::Catalog(Action::LeavePage|Action::CancelSearch)=>{
                        let _=remote.try_send(cmd.clone());
                        let _=local.try_send(cmd);
                        continue;
                    }
                    _=>{}
                }
                let index=usize::from(source.remote(&cmd));
                let sender=if index==1{&remote}else{&local};
                let open=matches!(cmd,Command::Open(_));
                let cmd=if matches!(&cmd,Command::Open(PageRequest::Playlist(s)) if s=="nav:liked" || s=="spotify:liked"){
                    Command::Open(PageRequest::Liked)
                }else{cmd};
                if let Err(e)=sender.try_send(cmd){
                    let msg="Медиатека занята. Повторите действие.".to_string();
                    let error=if matches!(e.into_inner(),Command::Catalog(Action::Merge(_))){Event::ImportFinished(Err(msg))}else if open {
                        pages.total+=1;pages.active=2;
                        Event::PageError{page_id:pages.total,message:msg}
                    }else{Event::Error(msg)};
                    let _=events.send(error).await;
                }else if open{pages.opened(index);}
                continue;
            }
            item=collection.recv()=>match item{Some(Event::Home(_))=>continue,Some(ev)=>(0,ev),None=>break},
            Some(item)=service.recv()=>{
                let ev=match item{
                    Event::Catalog(s)=>Event::ServerStatus(s),
                    Event::Playlists(p)=>{lists=p;source_lists(&source,remote_liked,&lists)}
                    Event::LikedCount(n)=>{remote_liked=n;source_lists(&source,n,&lists)}
                    Event::LocalCollections{..}=>continue,
                    Event::PageHeader{page_id,mut header} if header.uri=="liked"=>{
                        header.uri=liked_uri(&source).into();
                        header.title="Любимые на сервисе".into();
                        header.kind=super::CollectionKind::Playlist;
                        Event::PageHeader{page_id,header}
                    }
                    other=>other
                };
                (1,ev)
            }
        };
        if pages.translate(i, &mut event) {
            let _ = events.send(event).await;
        }
    }
    // Drain queued local edits even after the UI event receiver has gone.
    drop(collection);
    drop(service);
    drop(local);
    drop(remote);
    let _ = tokio::join!(writer, provider);
}

fn liked_uri(source: &Source) -> &'static str {
    match source {
        Source::Navidrome(_) => "nav:liked",
        Source::Spotify(_) => "spotify:liked",
    }
}
fn source_lists(source: &Source, n: u32, lists: &[super::PlaylistSummary]) -> Event {
    let mut entries = vec![super::PlaylistSummary {
        uri: liked_uri(source).into(),
        name: "Любимые на сервисе".into(),
        track_count: n,
        ..Default::default()
    }];
    entries.extend_from_slice(lists);
    Event::SourcePlaylists(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_pages_do_not_replace_shared_playlists() {
        let mut pages = Pages::default();
        pages.opened(1);
        pages.opened(0);
        let mut event = Event::PageTracks {
            page_id: 1,
            tracks: vec![],
            done: true,
        };
        assert!(!pages.translate(1, &mut event));
        assert!(pages.translate(0, &mut event));
        assert!(matches!(event, Event::PageTracks { page_id: 2, .. }));
    }
}
