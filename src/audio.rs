//! Background worker thread that owns all WinRT `AudioPlaybackConnection`
//! objects. The GUI talks to it over channels so blocking WinRT calls never
//! stall the UI.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows::Devices::Enumeration::DeviceInformation;
use windows::Media::Audio::{
    AudioPlaybackConnection, AudioPlaybackConnectionOpenResultStatus, AudioPlaybackConnectionState,
};

/// Commands the GUI can send to the worker.
pub enum Cmd {
    /// Re-enumerate Bluetooth devices that support audio playback (A2DP source).
    Refresh,
    /// Enable + open a connection for the given device id.
    Connect(String),
    /// Drop the connection for the given device id.
    Disconnect(String),
    /// Replace the list of saved (auto-connect) device ids.
    SetSaved(Vec<String>),
    /// Turn auto-connect on/off.
    SetAuto(bool),
}

/// Updates the worker sends back to the GUI.
pub enum Update {
    /// (id, friendly name) pairs of every eligible paired device.
    Devices(Vec<(String, String)>),
    /// New status string for one device id.
    Status(String, DevStatus),
}

#[derive(Clone, Debug, PartialEq)]
pub enum DevStatus {
    Disconnected,
    /// Connection is enabled/open on the PC side; waiting for the iPhone to
    /// actually pick this PC as its audio output.
    Waiting,
    /// The phone is streaming (connection state = Opened).
    Connected,
    Error(String),
}

impl DevStatus {
    pub fn label(&self) -> String {
        match self {
            DevStatus::Disconnected => "Disconnected".into(),
            DevStatus::Waiting => "Ready – select this PC on your iPhone".into(),
            DevStatus::Connected => "Connected ✓".into(),
            DevStatus::Error(e) => format!("Error: {e}"),
        }
    }
}

pub fn spawn(ctx: eframe::egui::Context, cmd_rx: Receiver<Cmd>, up_tx: Sender<Update>) {
    std::thread::spawn(move || worker(ctx, cmd_rx, up_tx));
}

fn worker(ctx: eframe::egui::Context, cmd_rx: Receiver<Cmd>, up_tx: Sender<Update>) {
    let mut conns: HashMap<String, AudioPlaybackConnection> = HashMap::new();
    let mut saved: Vec<String> = Vec::new();
    let mut auto = false;
    let mut last_tick = Instant::now() - Duration::from_secs(60);

    loop {
        match cmd_rx.recv_timeout(Duration::from_millis(750)) {
            Ok(Cmd::Refresh) => {
                let _ = up_tx.send(Update::Devices(list_devices()));
                ctx.request_repaint();
            }
            Ok(Cmd::Connect(id)) => {
                let st = connect(&mut conns, &id);
                let _ = up_tx.send(Update::Status(id, st));
                ctx.request_repaint();
            }
            Ok(Cmd::Disconnect(id)) => {
                conns.remove(&id); // dropping the object closes the connection
                let _ = up_tx.send(Update::Status(id, DevStatus::Disconnected));
                ctx.request_repaint();
            }
            Ok(Cmd::SetSaved(v)) => saved = v,
            Ok(Cmd::SetAuto(b)) => auto = b,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return, // GUI is gone
        }

        // Periodic housekeeping: poll live connections, retry saved devices.
        if last_tick.elapsed() >= Duration::from_secs(5) {
            last_tick = Instant::now();
            let mut dirty = false;

            for (id, conn) in &conns {
                let st = match conn.State() {
                    Ok(AudioPlaybackConnectionState::Opened) => DevStatus::Connected,
                    Ok(_) => DevStatus::Waiting,
                    Err(e) => DevStatus::Error(e.message().to_string()),
                };
                let _ = up_tx.send(Update::Status(id.clone(), st));
                dirty = true;
            }

            if auto {
                for id in saved.clone() {
                    if !conns.contains_key(&id) {
                        let st = connect(&mut conns, &id);
                        let _ = up_tx.send(Update::Status(id, st));
                        dirty = true;
                    }
                }
            }

            if dirty {
                ctx.request_repaint();
            }
        }
    }
}

/// Enumerate paired Bluetooth devices that can act as an audio playback source
/// (i.e. phones that can stream A2DP audio *to* this PC).
fn list_devices() -> Vec<(String, String)> {
    let inner = || -> windows::core::Result<Vec<(String, String)>> {
        let selector = AudioPlaybackConnection::GetDeviceSelector()?;
        let devices = DeviceInformation::FindAllAsyncAqsFilter(&selector)?.get()?;
        let mut out = Vec::new();
        for i in 0..devices.Size()? {
            let d = devices.GetAt(i)?;
            out.push((d.Id()?.to_string(), d.Name()?.to_string()));
        }
        Ok(out)
    };
    inner().unwrap_or_default()
}

/// Create (if needed), start, and open the connection for one device.
fn connect(conns: &mut HashMap<String, AudioPlaybackConnection>, id: &str) -> DevStatus {
    let inner = || -> windows::core::Result<DevStatus> {
        let conn = match conns.get(id) {
            Some(c) => c.clone(),
            None => {
                let c = AudioPlaybackConnection::TryCreateFromId(&id.into())?;
                conns.insert(id.to_string(), c.clone());
                c
            }
        };

        // Start() enables the connection so the phone is allowed to stream to
        // this PC; Open() actively activates it.
        conn.Start()?;
        let result = conn.Open()?;
        match result.Status()? {
            AudioPlaybackConnectionOpenResultStatus::Success => {
                match conn.State()? {
                    AudioPlaybackConnectionState::Opened => Ok(DevStatus::Connected),
                    _ => Ok(DevStatus::Waiting),
                }
            }
            AudioPlaybackConnectionOpenResultStatus::RequestTimedOut => {
                Ok(DevStatus::Error("request timed out (is the phone in range?)".into()))
            }
            AudioPlaybackConnectionOpenResultStatus::DeniedBySystem => {
                Ok(DevStatus::Error("denied by system".into()))
            }
            _ => Ok(DevStatus::Error("unknown failure".into())),
        }
    };

    match inner() {
        Ok(st) => st,
        Err(e) => {
            conns.remove(id);
            DevStatus::Error(e.message().to_string())
        }
    }
}
