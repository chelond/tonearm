//! User playlists live next to favorites. Entries retain both the provider ID and
//! the display metadata so opening a mixed collection never requires the network.
use super::{Library, Page};
use crate::library::{CollectionKind, PlaylistSummary, Tile, TrackItem};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Create {
        name: String,
        first: Option<Box<TrackItem>>,
    },
    Rename {
        uri: String,
        name: String,
    },
    Delete(String),
    Add {
        uri: String,
        item: Box<TrackItem>,
    },
    Remove {
        uri: String,
        track: String,
    },
}

#[derive(Default, Serialize, Deserialize, Clone)]
pub(super) struct Playlist {
    pub(super) uri: String,
    pub(super) name: String,
    pub(super) tracks: Vec<TrackItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) origin: Option<String>,
}

impl Playlist {
    pub(super) fn summary(&self) -> PlaylistSummary {
        PlaylistSummary {
            uri: self.uri.clone(),
            name: self.name.clone(),
            owner: String::new(),
            track_count: self.tracks.len() as u32,
            image_url: self
                .tracks
                .first()
                .and_then(|t| t.image_url.clone())
                .or_else(|| Some(format!("sleeve:{}", self.uri))),
        }
    }
}

fn clean(name: &str) -> Result<String, &'static str> {
    let s = name.trim();
    if s.is_empty() || s.chars().count() > 80 || s.chars().any(char::is_control) {
        return Err("Введите название длиной от 1 до 80 символов.");
    }
    Ok(s.into())
}

impl Library {
    pub(super) fn artist_lists(&self, artist: &str) -> Vec<Tile> {
        self.lists
            .iter()
            .filter_map(|list| {
                let track = list
                    .tracks
                    .iter()
                    .find(|t| t.artist_uri.as_deref() == Some(artist))?;
                Some(Tile {
                    kind: CollectionKind::Playlist,
                    uri: list.uri.clone(),
                    title: list.name.clone(),
                    subtitle: "Мой плейлист".into(),
                    image_url: track.image_url.clone().or_else(|| list.summary().image_url),
                })
            })
            .collect()
    }

    pub(super) fn playlist(&self, uri: &str) -> Option<Page> {
        let p = self.lists.iter().find(|p| p.uri == uri)?;
        let mut page = Page::new(
            uri,
            &p.name,
            "Мой плейлист",
            CollectionKind::Playlist,
            p.tracks.clone(),
        );
        page.header.image_url = p.summary().image_url;
        Some(page)
    }

    pub(super) fn edit(&mut self, edit: Edit) -> Result<(String, String), &'static str> {
        let missing = "Плейлист больше не существует";
        match edit {
            Edit::Create { name, first } => {
                let name = clean(&name)?;
                self.last_id = self
                    .last_id
                    .checked_add(1)
                    .ok_or("Слишком много плейлистов")?;
                let uri = format!("mix:{}", self.last_id);
                self.lists.insert(
                    0,
                    Playlist {
                        origin: None,
                        uri: uri.clone(),
                        name: name.clone(),
                        tracks: first.into_iter().map(|t| *t).collect(),
                    },
                );
                Ok((uri, format!("Создан плейлист «{name}»")))
            }
            Edit::Delete(uri) => {
                let index = self
                    .lists
                    .iter()
                    .position(|p| p.uri == uri)
                    .ok_or(missing)?;
                let p = self.lists.remove(index);
                Ok((uri, format!("Плейлист «{}» удалён", p.name)))
            }
            Edit::Rename { uri, name } => {
                let p = self
                    .lists
                    .iter_mut()
                    .find(|p| p.uri == uri)
                    .ok_or(missing)?;
                p.name = clean(&name)?;
                Ok((uri, "Название изменено".into()))
            }
            Edit::Add { uri, item } => {
                let p = self
                    .lists
                    .iter_mut()
                    .find(|p| p.uri == uri)
                    .ok_or(missing)?;
                if p.tracks.iter().any(|t| t.uri == item.uri) {
                    return Err("Трек уже есть в этом плейлисте");
                }
                p.tracks.push(*item);
                Ok((uri, format!("Добавлено в «{}»", p.name)))
            }
            Edit::Remove { uri, track } => {
                let p = self
                    .lists
                    .iter_mut()
                    .find(|p| p.uri == uri)
                    .ok_or(missing)?;
                p.tracks.retain(|t| t.uri != track);
                Ok((uri, "Трек убран из плейлиста".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_playlist_round_trip_and_stable_identity() {
        let local = TrackItem {
            uri: "file:///demo.mp3".into(),
            ..Default::default()
        };
        let remote = TrackItem {
            uri: "audius:track:A5".into(),
            ..Default::default()
        };
        let mut db = Library::default();
        assert!(
            db.edit(Edit::Create {
                name: "  ".into(),
                first: None
            })
            .is_err()
        );
        let (id, _) = db
            .edit(Edit::Create {
                name: "Вечер".into(),
                first: Some(Box::new(local.clone())),
            })
            .unwrap();
        let add = Edit::Add {
            uri: id.clone(),
            item: Box::new(remote.clone()),
        };
        db.edit(add.clone()).unwrap();
        assert!(db.edit(add).is_err());
        db.edit(Edit::Rename {
            uri: id.clone(),
            name: " Утро ".into(),
        })
        .unwrap();
        let bytes = serde_json::to_vec(&db).unwrap();
        let mut db: Library = serde_json::from_slice(&bytes).unwrap();
        let p = db.playlist(&id).unwrap();
        assert_eq!(p.header.title, "Утро");
        assert_eq!(p.tracks, [local.clone(), remote.clone()]);
        db.edit(Edit::Remove {
            uri: id.clone(),
            track: local.uri,
        })
        .unwrap();
        assert_eq!(db.playlist(&id).unwrap().tracks, [remote]);
        db.edit(Edit::Delete(id.clone())).unwrap();
        assert!(db.playlist(&id).is_none());
        let (new, _) = db
            .edit(Edit::Create {
                name: "Утро".into(),
                first: None,
            })
            .unwrap();
        assert_ne!(id, new);
    }
}
