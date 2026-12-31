//! `iphone-mic camera …`: steers the camera of the daemon already running,
//! through a socket in the user's runtime directory. A request is one line of
//! `key=value` words; the reply is text up to the end of the stream, starting
//! with `error: ` if it failed.

use crate::camera::Shared;
use anyhow::{bail, Context, Result};
use iphone_mic_protocol::video::{Lens, ToPhone};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(clap::Args)]
pub struct CameraArgs {
    /// Switch lens.
    #[arg(long, value_parser = ["front", "wide", "ultrawide", "tele"])]
    lens: Option<String>,
    /// Zoom factor, 1 being the whole view of the lens.
    #[arg(long, value_parser = parse_zoom)]
    zoom: Option<u16>,
    /// The light next to the back camera.
    #[arg(long, value_parser = ["on", "off"])]
    torch: Option<String>,
    /// Hold focus, exposure and white balance as they are now.
    #[arg(long, value_parser = ["on", "off"])]
    focus_lock: Option<String>,
}

fn parse_zoom(s: &str) -> Result<u16, String> {
    match s.parse::<f32>() {
        Ok(z) if (1.0..=100.0).contains(&z) => Ok((z * 100.0).round() as u16),
        _ => Err("a number from 1".into()),
    }
}

fn socket_path() -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR isn't set")?;
    Ok(PathBuf::from(dir).join("iphone-mic.sock"))
}

pub fn run_client(args: &CameraArgs) -> Result<()> {
    let mut words = Vec::new();
    if let Some(v) = &args.lens {
        words.push(format!("lens={v}"));
    }
    if let Some(v) = args.zoom {
        words.push(format!("zoom={v}"));
    }
    if let Some(v) = &args.torch {
        words.push(format!("torch={v}"));
    }
    if let Some(v) = &args.focus_lock {
        words.push(format!("focus-lock={v}"));
    }
    let mut s = UnixStream::connect(socket_path()?)
        .context("no iphone-mic daemon with a camera is running")?;
    s.set_read_timeout(Some(TIMEOUT))?;
    writeln!(s, "{}", words.join(" "))?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).context("waiting for the daemon")?;
    match reply.strip_prefix("error: ") {
        Some(e) => bail!("{}", e.trim_end()),
        None => print!("{reply}"),
    }
    Ok(())
}

fn parse_request(line: &str) -> Result<Vec<ToPhone>> {
    line.split_whitespace()
        .map(|word| {
            let (key, value) = word.split_once('=').context("expected key=value")?;
            let on = || match value {
                "on" => Ok(true),
                "off" => Ok(false),
                _ => bail!("{key} is on or off"),
            };
            Ok(match key {
                "lens" => ToPhone::Lens(Lens::from_name(value).context("unknown lens")?),
                "zoom" => ToPhone::Zoom(value.parse()?),
                "torch" => ToPhone::Torch(on()?),
                "focus-lock" => ToPhone::FocusLock(on()?),
                _ => bail!("unknown setting '{key}'"),
            })
        })
        .collect()
}

pub fn serve(camera: Arc<Shared>) -> Result<()> {
    let path = socket_path()?;
    let listener = match UnixListener::bind(&path) {
        // Left behind by a daemon that was killed, unless one still answers.
        Err(e) if e.kind() == ErrorKind::AddrInUse && UnixStream::connect(&path).is_err() => {
            std::fs::remove_file(&path)?;
            UnixListener::bind(&path)
        }
        other => other,
    }
    .with_context(|| format!("listening on {}", path.display()))?;
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for client in listener.incoming().flatten() {
            if let Err(e) = answer(client, &camera) {
                log::debug!("control: {e:#}");
            }
        }
    })?;
    Ok(())
}

fn answer(mut client: UnixStream, camera: &Shared) -> Result<()> {
    client.set_read_timeout(Some(TIMEOUT))?;
    client.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&client).take(1024)).read_line(&mut line)?;
    match parse_request(&line).and_then(|messages| camera.control(&messages)) {
        Ok(text) => writeln!(client, "{text}")?,
        Err(e) => writeln!(client, "error: {e:#}")?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        assert_eq!(parse_request("\n").unwrap(), []);
        assert_eq!(
            parse_request("lens=ultrawide zoom=150 torch=on focus-lock=off\n").unwrap(),
            [
                ToPhone::Lens(Lens::UltraWide),
                ToPhone::Zoom(150),
                ToPhone::Torch(true),
                ToPhone::FocusLock(false)
            ]
        );
        for bad in ["lens=macro", "torch=maybe", "zoom", "speed=1"] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_zoom("1.5"), Ok(150));
        assert!(parse_zoom("0.5").is_err());
    }
}
