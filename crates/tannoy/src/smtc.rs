//! The Windows source: the system media transport controls (SMTC), which
//! every player that answers the media keys and shows in the volume flyout
//! (Spotify, Chrome, Edge, Firefox, Media Player, VLC) reports to.
//!
//! Like MPRIS, nothing polls: the session manager says when sessions come
//! and go, and each session says when its track, its playback state or its
//! timeline changed. Those callbacks run on Windows' thread pool and only
//! queue a message; one worker thread reads the sessions and reports them
//! to the daemon. Every call into WinRT gives up after 3 seconds.
//!
//! SMTC has no way to bring a player's window forward, and a session names
//! its app only by AppUserModelID, so a player's name is a best guess from
//! that ID.

use crate::daemon::{self, Shared};
use crate::source::{Control, Source};
use anyhow::{Result, anyhow};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tannoy_core::model::{Player, Status};
use tannoy_core::{art, paths, smtc};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as MediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Media::MediaPlaybackAutoRepeatMode;
use windows::Storage::Streams::DataReader;
use windows_future::IAsyncOperation;

/// How long any one WinRT call may take.
const TIMEOUT: Duration = Duration::from_secs(3);

enum Msg {
    /// Sessions came or went (or the config changed): read them all again.
    /// The sender, when there is one, hears when it is done.
    Sync(Option<SyncSender<()>>),
    /// One session changed.
    Read(String),
}

pub struct Smtc {
    tx: Sender<Msg>,
    rx: Mutex<Option<Receiver<Msg>>>,
    /// The sessions by player id (`bus`), for controls and positions.
    sessions: Arc<Mutex<BTreeMap<String, Session>>>,
}

impl Smtc {
    pub fn new() -> Smtc {
        let (tx, rx) = std::sync::mpsc::channel();
        Smtc {
            tx,
            rx: Mutex::new(Some(rx)),
            sessions: Arc::default(),
        }
    }

    fn session(&self, id: &str) -> Result<Session> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("{id} went away"))
    }
}

impl Source for Smtc {
    fn name(&self) -> &'static str {
        "the system media controls (SMTC)"
    }

    fn watch(&self, d: &Shared) {
        let Some(rx) = self.rx.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let worker = Worker {
            d: d.clone(),
            tx: self.tx.clone(),
            sessions: self.sessions.clone(),
            manager: None,
        };
        std::thread::spawn(move || worker.run(rx));
    }

    fn scan(&self, _d: &Shared) -> Vec<std::thread::JoinHandle<()>> {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        if self.tx.send(Msg::Sync(Some(done))).is_err() {
            return vec![];
        }
        vec![std::thread::spawn(move || {
            let _ = wait.recv_timeout(TIMEOUT * 3);
        })]
    }

    fn position(&self, p: &Player) -> Result<i64> {
        let t = self.session(&p.bus)?.GetTimelineProperties()?;
        let mut pos = smtc::ticks_to_us(t.Position()?.Duration - t.StartTime()?.Duration) as f64;
        // The position is as of the last update; a playing track has moved
        // on since.
        if p.status == Status::Playing
            && let Some(at) = smtc::unix_seconds(t.LastUpdatedTime()?.UniversalTime)
        {
            pos += (tannoy_core::now() - at).max(0.0) * 1e6 * p.rate.max(0.0);
        }
        Ok(pos as i64)
    }

    fn control(&self, p: &Player, c: Control) -> Result<()> {
        let s = self.session(&p.bus)?;
        let op = match c {
            Control::PlayPause => s.TryTogglePlayPauseAsync()?,
            Control::Next => s.TrySkipNextAsync()?,
            Control::Previous => s.TrySkipPreviousAsync()?,
            Control::Raise => {
                return Err(anyhow!(
                    "Windows media controls cannot bring a window forward"
                ));
            }
            Control::Shuffle(on) => s.TryChangeShuffleActiveAsync(on)?,
            Control::Loop(status) => s.TryChangeAutoRepeatModeAsync(
                MediaPlaybackAutoRepeatMode(smtc::repeat_mode(status)),
            )?,
            Control::Position { target, .. } => {
                let start = s.GetTimelineProperties()?.StartTime()?.Duration;
                s.TryChangePlaybackPositionAsync(start + smtc::us_to_ticks(target))?
            }
        };
        if wait(op)? {
            Ok(())
        } else {
            Err(anyhow!("{} refused", p.name))
        }
    }
}

/// Waits for a WinRT operation, at most [`TIMEOUT`]. The completion only
/// says it is done; the result is read here, so it never crosses threads.
fn wait<T>(op: IAsyncOperation<T>) -> Result<T>
where
    T: windows::core::RuntimeType + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    op.when(move |_| {
        let _ = tx.send(());
    })?;
    rx.recv_timeout(TIMEOUT)
        .map_err(|_| anyhow!("no answer in {} seconds", TIMEOUT.as_secs()))?;
    Ok(op.GetResults()?)
}

/// A handler that queues a read of session `id`.
fn on_change<A>(tx: Sender<Msg>, id: String) -> TypedEventHandler<Session, A>
where
    A: windows::core::RuntimeType + 'static,
{
    TypedEventHandler::new(move |_, _| {
        let _ = tx.send(Msg::Read(id.clone()));
        Ok(())
    })
}

/// Reads sessions on one thread and reports them to the daemon.
struct Worker {
    d: Shared,
    tx: Sender<Msg>,
    sessions: Arc<Mutex<BTreeMap<String, Session>>>,
    manager: Option<Manager>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Msg>) {
        match self.connect() {
            Ok(m) => self.manager = Some(m),
            Err(e) => eprintln!("tannoy: the system media controls are not available: {e:#}"),
        }
        loop {
            let msg = if self.manager.is_some() {
                rx.recv().ok()
            } else {
                // Nothing can report changes yet: look again now and then.
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => Some(Msg::Sync(None)),
                    Err(RecvTimeoutError::Disconnected) => None,
                }
            };
            let Some(msg) = msg else { return };
            match msg {
                Msg::Sync(done) => {
                    if let Err(e) = self.sync() {
                        eprintln!("tannoy: reading media sessions: {e:#}");
                    }
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
                Msg::Read(id) => self.read(&id),
            }
        }
    }

    /// The session manager, told to report sessions coming and going.
    fn connect(&self) -> Result<Manager> {
        let m = wait(Manager::RequestAsync()?)?;
        let tx = self.tx.clone();
        m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Msg::Sync(None));
            Ok(())
        }))?;
        Ok(m)
    }

    /// Matches the manager's sessions to the ones known, watches the new
    /// ones, forgets the gone ones, and reads them all.
    fn sync(&mut self) -> Result<()> {
        if self.manager.is_none() {
            // It was not there when the daemon started.
            self.manager = Some(self.connect()?);
        }
        let Some(m) = &self.manager else {
            return Ok(());
        };
        let now: Vec<Session> = m.GetSessions()?.into_iter().collect();
        let mut known = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let gone: Vec<String> = known
            .iter()
            .filter(|(_, s)| !now.contains(s))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            known.remove(id);
        }
        let mut added = vec![];
        for s in now {
            if known.values().any(|k| *k == s) {
                continue;
            }
            // One session that cannot be read must not cost the others.
            let aumid = match s.SourceAppUserModelId() {
                Ok(a) => a.to_string_lossy(),
                Err(e) => {
                    eprintln!("tannoy: a media session without a name: {e:#}");
                    continue;
                }
            };
            let id = (1..)
                .map(|n| {
                    if n == 1 {
                        aumid.clone()
                    } else {
                        format!("{aumid}#{n}")
                    }
                })
                .find(|id| !known.contains_key(id))
                .unwrap_or_default();
            if let Err(e) = self.listen(&s, &id) {
                eprintln!("tannoy: listening to {id}: {e:#}");
                continue;
            }
            known.insert(id.clone(), s);
            added.push(id);
        }
        let ids: Vec<String> = known.keys().cloned().collect();
        drop(known);
        for id in gone {
            daemon::forget(&self.d, &id);
        }
        for id in ids {
            self.read(&id);
        }
        Ok(())
    }

    /// Queues a read of session `id` whenever it reports a change.
    fn listen(&self, s: &Session, id: &str) -> Result<()> {
        let (tx, id) = (self.tx.clone(), id.to_string());
        s.MediaPropertiesChanged(&on_change(tx.clone(), id.clone()))?;
        s.PlaybackInfoChanged(&on_change(tx.clone(), id.clone()))?;
        s.TimelinePropertiesChanged(&on_change(tx, id))?;
        Ok(())
    }

    fn read(&self, id: &str) {
        let s = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned();
        let Some(s) = s else { return };
        let art = {
            let st = self.d.lock();
            st.m.cfg.art.enabled
        };
        match player(id, &s, art) {
            Ok(p) => daemon::put(&self.d, p),
            Err(e) => eprintln!("tannoy: reading {id}: {e:#}"),
        }
    }
}

/// Everything SMTC says about one session, as a [`Player`].
fn player(id: &str, s: &Session, with_art: bool) -> Result<Player> {
    let aumid = s.SourceAppUserModelId()?.to_string_lossy();
    let key = smtc::player_key(&aumid);
    let mut p = Player {
        bus: id.to_string(),
        name: smtc::app_name(&key),
        key,
        rate: 1.0,
        can_control: true,
        ..Default::default()
    };
    let info = s.GetPlaybackInfo()?;
    p.status = match info.PlaybackStatus()? {
        PlaybackStatus::Playing => Status::Playing,
        PlaybackStatus::Paused => Status::Paused,
        _ => Status::Stopped,
    };
    let c = info.Controls()?;
    p.can_play = c.IsPlayEnabled()? || c.IsPlayPauseToggleEnabled()?;
    p.can_pause = c.IsPauseEnabled()? || c.IsPlayPauseToggleEnabled()?;
    p.can_go_next = c.IsNextEnabled()?;
    p.can_go_previous = c.IsPreviousEnabled()?;
    p.can_seek = c.IsPlaybackPositionEnabled()?;
    if let Ok(r) = info.PlaybackRate().and_then(|r| r.Value())
        && r > 0.0
    {
        p.rate = r;
    }
    if c.IsShuffleEnabled()? {
        p.shuffle = Some(
            info.IsShuffleActive()
                .and_then(|v| v.Value())
                .unwrap_or(false),
        );
    }
    if c.IsRepeatEnabled()? {
        p.loop_status = info
            .AutoRepeatMode()
            .and_then(|v| v.Value())
            .ok()
            .and_then(|m| smtc::loop_status(m.0))
            .or(Some("None"))
            .map(String::from);
    }

    let t = s.GetTimelineProperties()?;
    let start = t.StartTime()?.Duration;
    let length = smtc::ticks_to_us(t.EndTime()?.Duration - start);
    p.track.length = (length > 0).then_some(length);
    p.position = smtc::ticks_to_us(t.Position()?.Duration - start);
    p.position_at =
        smtc::unix_seconds(t.LastUpdatedTime()?.UniversalTime).unwrap_or_else(tannoy_core::now);

    let m = wait(s.TryGetMediaPropertiesAsync()?)?;
    let text = |r: windows::core::Result<windows::core::HSTRING>| {
        r.map(|h| h.to_string_lossy().trim().to_string())
            .unwrap_or_default()
    };
    p.track.title = text(m.Title());
    let artist = text(m.Artist());
    if !artist.is_empty() {
        p.track.artists = vec![artist.clone()];
    }
    p.track.album = text(m.AlbumTitle());
    let album_artist = text(m.AlbumArtist());
    if !album_artist.is_empty() {
        p.track.album_artists = vec![album_artist];
    }
    if let Ok(genres) = m.Genres() {
        p.track.genres = genres
            .into_iter()
            .map(|g| g.to_string_lossy())
            .filter(|g| !g.trim().is_empty())
            .collect();
    }
    if with_art && !p.track.is_empty() {
        let key = smtc::art_key(&aumid, &p.track.title, &artist, &p.track.album);
        let dir = paths::art_dir();
        if art::cached(&dir, &key).is_some() {
            p.track.art_url = Some(key);
        } else {
            match thumbnail(&m).and_then(|b| art::store(&dir, &key, &b)) {
                Ok(_) => p.track.art_url = Some(key),
                Err(e) => eprintln!("tannoy: no cover from {id}: {e:#}"),
            }
        }
    }
    Ok(p)
}

/// The track's cover, as the player handed it to Windows.
fn thumbnail(m: &MediaProperties) -> Result<Vec<u8>> {
    let stream = wait(m.Thumbnail()?.OpenReadAsync()?)?;
    let size = stream.Size()?;
    if size == 0 || size > art::MAX_BYTES {
        return Err(anyhow!("a cover of {size} bytes"));
    }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    let n = wait(reader.LoadAsync(size as u32)?)?;
    let mut buf = vec![0u8; n as usize];
    reader.ReadBytes(&mut buf)?;
    Ok(buf)
}
