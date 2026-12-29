use librespot::{
    core::{cache::Cache, Session, SessionConfig, SpotifyUri},
    discovery::Credentials,
    metadata::{Metadata, Playlist, Track},
    oauth::OAuthClientBuilder,
    playback::{audio_backend, config::*, mixer::{softmixer::SoftMixer, Mixer, MixerConfig}, player::{Player, PlayerEventChannel}},
    protocol::playlist4_external::SelectedListContent,
};
use protobuf::Message;
use std::{path::PathBuf, sync::Arc};

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
pub struct Engine {
    pub session: Session,
    pub player: Arc<Player>,
    pub mixer: Arc<SoftMixer>,
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    PathBuf::from(base).join("Brume")
}

fn cache() -> Res<Cache> {
    let d = dir();
    Ok(Cache::new(Some(d.clone()), None, Some(d.join("audio")), Some(512 << 20))?)
}

pub fn saved() -> bool {
    cache().ok().and_then(|c| c.credentials()).is_some()
}

pub fn logout() {
    let _ = std::fs::remove_file(dir().join("credentials.json"));
}

pub async fn connect() -> Res<(Engine, PlayerEventChannel)> {
    let config = SessionConfig::default();
    let cache = cache()?;
    let creds = match cache.credentials() {
        Some(c) => c,
        None => {
            let id = config.client_id.clone();
            let token = tokio::task::spawn_blocking(move || -> Res<String> {
                let client = OAuthClientBuilder::new(&id, "http://127.0.0.1:8898/login", vec!["streaming", "playlist-read-private", "user-library-read"])
                    .open_in_browser()
                    .build()?;
                Ok(client.get_access_token()?.access_token)
            })
            .await??;
            Credentials::with_access_token(token)
        }
    };
    let session = Session::new(config, Some(cache));
    session.connect(creds, true).await?;
    let mixer = Arc::new(SoftMixer::open(MixerConfig::default())?);
    let sink = audio_backend::find(None).ok_or("Aucune sortie audio")?;
    let cfg = PlayerConfig { bitrate: Bitrate::Bitrate160, ..Default::default() };
    let player = Player::new(cfg, session.clone(), mixer.get_soft_volume(), move || sink(None, AudioFormat::default()));
    let events = player.get_player_event_channel();
    Ok((Engine { session, player, mixer }, events))
}

impl Engine {
    pub async fn playlists(&self) -> Res<Vec<(String, String)>> {
        let mut out = vec![("Titres likés".into(), format!("spotify:user:{}:collection", self.session.username()))];
        let mut from = 0;
        loop {
            let bytes = self.session.spclient().get_rootlist(from, Some(100)).await?;
            let list = SelectedListContent::parse_from_bytes(&bytes)?;
            let items = &list.contents.items;
            for (i, item) in items.iter().enumerate() {
                let uri = item.uri();
                if !uri.contains(":playlist:") { continue; }
                let mut name = list.contents.meta_items.get(i).map(|m| m.attributes.name().to_owned()).unwrap_or_default();
                if name.is_empty() {
                    let Ok(id) = SpotifyUri::from_uri(uri) else { continue };
                    name = Playlist::get(&self.session, &id).await.map(|p| p.attributes.name).unwrap_or_else(|_| "Playlist".into());
                }
                out.push((name, uri.to_owned()));
            }
            from += items.len();
            if items.len() < 100 { break; }
        }
        Ok(out)
    }

    pub async fn tracks(&self, uri: &str) -> Res<Vec<SpotifyUri>> {
        if uri.contains(":playlist:") {
            let p = Playlist::get(&self.session, &SpotifyUri::from_uri(uri)?).await?;
            return Ok(p.tracks().filter(|u| matches!(u, SpotifyUri::Track { .. })).cloned().collect());
        }
        let ctx = self.session.spclient().get_context(uri).await?;
        let mut out = Vec::new();
        let add = |out: &mut Vec<SpotifyUri>, u: &str| {
            if u.starts_with("spotify:track:") {
                if let Ok(u) = SpotifyUri::from_uri(u) { out.push(u) }
            }
        };
        for page in &ctx.pages {
            for t in &page.tracks { add(&mut out, t.uri()) }
            let mut next = page.next_page_url.clone().or_else(|| page.tracks.is_empty().then(|| page.page_url.clone()).flatten());
            for _ in 0..200 {
                let Some(url) = next.filter(|u| !u.is_empty()) else { break };
                let v: serde_json::Value = serde_json::from_slice(&self.session.spclient().get_next_page(&url).await?)?;
                for t in v["tracks"].as_array().into_iter().flatten() { add(&mut out, t["uri"].as_str().unwrap_or("")) }
                next = v["next_page_url"].as_str().or(v["nextPageUrl"].as_str()).map(str::to_owned);
            }
            if uri.starts_with("spotify:search:") { break; }
        }
        Ok(out)
    }

    pub async fn info(&self, uri: &SpotifyUri) -> Res<(String, String, u32)> {
        let t = Track::get(&self.session, uri).await?;
        let artists = t.artists.0.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
        Ok((t.name, artists, t.duration as u32))
    }
}
