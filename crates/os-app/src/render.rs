// Copyright (C) 2026 ItsAlphaNeon
// Copyright (C) 2026 thacer13
// SPDX-License-Identifier: GPL-3.0-or-later
// This file is part of Lemon Studio: https://github.com/ItsAlphaNeon/Lemon-Studio

//! Renders a project file without a window, the way FILE > Export audio does: the project opens as in the app
//! (Lemon Sampler on sampler channels, the built-in effects and the plugins of the last plugin scan), the hosted
//! plugins run offline at the render rate, and the song is written as a 32-bit float WAV. It also prints what plays
//! each channel and mixer slot. No audio device is opened.
//!
//! `lemonstudio --render <project.flp> <out.wav> [--rate HZ] [--seconds S] [--from TICK] [--builtin-only]`
//!
//! - `--rate` (44100): the render rate; every plugin starts at it.
//! - `--seconds`: stop after this many seconds of song.
//! - `--from` (0): start at this tick, as playback started there does.
//! - `--builtin-only`: host only Lemon Studio's own plugins, not the installed ones the last scan found (a render
//!   that is the same on every machine).
//!
//! The ignored test `render_project` does the same from environment variables (`OS_RENDER_FLP`, `OS_RENDER_OUT`,
//! `OS_RENDER_RATE`, `OS_RENDER_SECS`, `OS_RENDER_FROM`, `OS_RENDER_SCAN`=1 to scan the installed plugins in-process).
// spec: audio/export.md

use std::path::PathBuf;
use std::time::{Duration, Instant};

use os_engine::{Engine, PlayMode};
use os_model::ChannelKind;

/// The plugins a render hosts besides Lemon Studio's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosted {
    /// Only the built-in plugins.
    Builtin,
    /// The built-in plugins and those of the last plugin scan, as the app starts with.
    LastScan,
    /// The built-in plugins and a fresh scan of the plugin folders, in this process (tests).
    #[cfg(test)]
    ScanNow,
}

/// What to render and how.
#[derive(Debug, Clone)]
pub struct Opts {
    pub project: PathBuf,
    pub out: PathBuf,
    pub rate: u32,
    pub hosted: Hosted,
    /// Stop after this many seconds of song.
    pub seconds: Option<f64>,
    /// Start at this tick.
    pub from: u64,
    /// Skip effect slots on the Master track (pre-master render).
    pub no_master_fx: bool,
    /// Write non-silent post-fader mixer tracks as separate WAV files in this directory.
    pub stems: Option<PathBuf>,
    /// Include Master (track 0) when writing `--stems`.
    pub stems_master: bool,
    /// Filename prefix for `--stems` (defaults to the project file stem).
    pub stems_prefix: Option<String>,
    /// Extra folders to search for missing samples (repeatable `--sample-dir`).
    pub sample_dirs: Vec<PathBuf>,
}

impl Opts {
    pub fn new(project: PathBuf, out: PathBuf) -> Opts {
        Opts {
            project,
            out,
            rate: 44100,
            hosted: Hosted::LastScan,
            seconds: None,
            from: 0,
            no_master_fx: false,
            stems: None,
            stems_master: false,
            stems_prefix: None,
            sample_dirs: Vec::new(),
        }
    }
}

/// `lemonstudio --render ...`: renders and returns the process's exit code (0 done, 1 failed, 2 wrong arguments).
pub fn cli(args: &[String]) -> i32 {
    let o = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("lemonstudio --render: {e}");
            eprintln!("usage: lemonstudio --render <project.flp> <out.wav> [--rate HZ] [--seconds S] [--from TICK] [--builtin-only] [--no-master-fx] [--stems DIR] [--stems-master] [--stems-prefix NAME] [--sample-dir DIR]");
            return 2;
        }
    };
    match render(&o) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("lemonstudio --render: {e}");
            1
        }
    }
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut paths = Vec::new();
    let (mut rate, mut seconds, mut from, mut hosted) = (44100u32, None, 0u64, Hosted::LastScan);
    let (mut no_master_fx, mut stems, mut stems_master, mut stems_prefix) = (false, None, false, None);
    let mut sample_dirs = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--rate" => rate = value("--rate")?.parse().map_err(|e| format!("--rate: {e}"))?,
            "--seconds" => seconds = Some(value("--seconds")?.parse().map_err(|e| format!("--seconds: {e}"))?),
            "--from" => from = value("--from")?.parse().map_err(|e| format!("--from: {e}"))?,
            "--builtin-only" => hosted = Hosted::Builtin,
            "--no-master-fx" => no_master_fx = true,
            "--stems" => stems = Some(PathBuf::from(value("--stems")?)),
            "--stems-master" => stems_master = true,
            "--stems-prefix" => stems_prefix = Some(value("--stems-prefix")?),
            "--sample-dir" => sample_dirs.push(PathBuf::from(value("--sample-dir")?)),
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            s => paths.push(PathBuf::from(s)),
        }
    }
    let [project, out]: [PathBuf; 2] = paths.try_into().map_err(|_| "needs a project file and an output file".to_string())?;
    if !(8000..=384000).contains(&rate) {
        return Err(format!("--rate {rate}: outside 8000..384000"));
    }
    Ok(Opts {
        rate,
        seconds,
        from,
        hosted,
        no_master_fx,
        stems,
        stems_master,
        stems_prefix,
        sample_dirs,
        ..Opts::new(project, out)
    })
}

/// Renders `o.project` into `o.out`. Progress and what plays each channel go to standard error.
pub fn render(o: &Opts) -> Result<(), String> {
    // The audio thread must not open the user's audio device (an ASIO driver opens at start).
    crate::transport::headless();
    let mut ses = crate::session::Session::new(os_model::Project::default(), crate::transport::Transport::new(crate::factory_folder::dir(&crate::settings_file::store())), crate::settings_file::store());
    ses.plugins = match o.hosted {
        Hosted::Builtin => crate::plugins::Plugins::builtins(),
        Hosted::LastScan => crate::project_io::last_scan(),
        #[cfg(test)]
        Hosted::ScanNow => crate::plugins::Plugins::scan(),
    };
    // Instances start at the render rate (`Plugins::create_with` activates at the current rate).
    ses.plugins.set_rate(o.rate);
    if !o.sample_dirs.is_empty() {
        let mut dirs = os_engine::sample::search_folders();
        for d in &o.sample_dirs {
            if !dirs.contains(d) {
                dirs.push(d.clone());
            }
        }
        os_engine::sample::set_search_folders(dirs);
    }
    match crate::project_io::open_headless(&mut ses, &o.project) {
        Ok(m) => eprintln!("OPEN {m}"),
        Err(e) => {
            eprintln!("OPEN {e}");
            return Err(format!("could not open {}", o.project.display()));
        }
    }
    let t0 = Instant::now();
    while ses.loading.is_some() && t0.elapsed() < Duration::from_secs(300) {
        crate::project_io::host_tick(&mut ses);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Effects, wrapped plugins and 3x Osc are hosted on the ticks after loading.
    let mut last = usize::MAX;
    for _ in 0..400 {
        crate::project_io::host_tick(&mut ses);
        let n = ses.plugins.hosted.len();
        if n == last && t0.elapsed() > Duration::from_secs(2) {
            break;
        }
        last = n;
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("HOSTED {} in {:.1} s", ses.plugins.hosted.len(), t0.elapsed().as_secs_f64());
    report(&ses);

    ses.plugins.set_offline(true);
    let mut project = crate::rack::play_project_in(&ses);
    if std::env::var_os("OS_FORCE_UNMUTE_TRK0").is_some() {
        for a in &mut project.arrangements {
            if let Some(t) = a.tracks.get_mut(0) {
                t.enabled = true;
            }
        }
        eprintln!("DIAG force-unmuted playlist track 0 (in memory only)");
    }
    if std::env::var_os("OS_FORCE_MASTER_FX").is_some() {
        if let Some(m) = project.mixer.iter_mut().find(|m| m.index == 0) {
            m.slots_enabled = true;
        }
        eprintln!("DIAG force-enabled MIX 0 slots_enabled (in memory only)");
    }
    let mut library = crate::transport::host_library(crate::factory_folder::dir(&crate::settings_file::store()));
    if !o.sample_dirs.is_empty() {
        let mut dirs = os_engine::sample::search_folders();
        for d in &o.sample_dirs {
            if !dirs.contains(d) {
                dirs.push(d.clone());
            }
        }
        os_engine::sample::set_search_folders(dirs);
    }
    lemon_sampler::set_host_ticks(project.ppq);
    let mut e = Engine::with_instruments(&project, &mut library, o.rate, PlayMode::Song, &ses.plugins.instruments());
    for (path, err) in &library.failures {
        eprintln!("SAMPLE_FAIL {path} -> {err}");
    }
    crate::effect_ports::attach_effects(&mut e, &project, ses.plugins.effects());
    crate::effect_ports::attach_outputs(&mut e, &project);
    if o.no_master_fx {
        e.set_effects(true, false);
    }
    if o.stems.is_some() {
        e.set_track_capture(true);
    }
    if o.from > 0 {
        e.seek_tick(o.from);
    } else {
        // As the export: from the start marker, jumping at skips (spec: audio/song-structure.md "Time markers").
        e.follow_markers();
    }
    let rate = u64::from(o.rate);
    let len = e.length().max(1);
    let limit = o.seconds.map_or(u64::MAX, |s| (s.max(0.0) * rate as f64) as u64);
    let cap = (len + rate * 30).min(limit);
    let mut audio: Vec<f32> = Vec::new();
    let mut stem_writer = o.stems.as_deref().map(|dir| {
        StemWriter::new(dir, o.stems_prefix.as_deref(), &o.project, &ses.project, o.rate, o.stems_master)
    });
    let mut stem_err: Option<String> = None;
    let mut flush_counter = 0usize;
    let t1 = Instant::now();
    loop {
        let done = e.render_ticks(32, &mut audio);
        flush_counter += 1;
        if let Some(sw) = stem_writer.as_mut() {
            if flush_counter >= 32 || done || audio.len() as u64 / 2 >= cap {
                flush_counter = 0;
                if let Err(err) = sw.push(e.take_track_audio()) {
                    stem_err = Some(err);
                    break;
                }
            }
        }
        if done || audio.len() as u64 / 2 >= cap {
            break;
        }
    }
    let stems_written = match (stem_err, stem_writer) {
        (Some(err), Some(sw)) => {
            sw.abort();
            Err(err)
        }
        (None, Some(sw)) => sw.finish(),
        _ => Ok(()),
    };
    drop(e);
    let written = std::fs::File::create(&o.out).and_then(|file| {
        let mut w = std::io::BufWriter::new(file);
        os_engine::wav::write_f32_stereo(&mut w, o.rate, &audio)?;
        std::io::Write::flush(&mut w)
    });
    let peak = audio.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    eprintln!("RENDERED {:.2} s (song {:.2} s) at {} Hz in {:.1} s, peak {peak:.3}", audio.len() as f64 / 2.0 / rate as f64, len as f64 / rate as f64, o.rate, t1.elapsed().as_secs_f64());
    crate::project_io::reset_hosted(&mut ses);
    // The instances let go are destroyed now, on this thread, as the window does at exit: left on the retired list
    // they were destroyed in the process's exit, after Windows had ended their threads, and a plugin that joins a
    // thread of its own in its destructor (Citrus) aborted the process: a render that had written its file exited 127.
    drop(ses);
    crate::plugins::sweep_retired();
    written.map_err(|e| format!("{}: {e}", o.out.display())).and(stems_written)
}

/// Below this (-96 dB) a split mixer track is silent and skipped (matches `os_session::export`).
const STEM_SILENT: f32 = 1.584_893_1e-5;

struct StemTrack {
    index: usize,
    path: PathBuf,
    writer: Option<std::io::BufWriter<std::fs::File>>,
    bytes: u64,
    peak: f32,
}

/// Streams post-fader mixer tracks to 32-bit float stereo WAV files in `dir` with bounded RAM.
struct StemWriter {
    dir: PathBuf,
    base: String,
    names: Vec<(usize, String)>,
    rate: u32,
    include_master: bool,
    tracks: Vec<StemTrack>,
    dir_created: bool,
}

impl StemWriter {
    fn sanitize(s: &str) -> String {
        s.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect()
    }

    fn new(
        dir: &std::path::Path,
        prefix: Option<&str>,
        project_path: &std::path::Path,
        project: &os_model::Project,
        rate: u32,
        include_master: bool,
    ) -> StemWriter {
        let base = prefix
            .filter(|s| !s.trim().is_empty())
            .map(Self::sanitize)
            .or_else(|| project_path.file_stem().map(|s| Self::sanitize(&s.to_string_lossy())))
            .unwrap_or_else(|| "render".into());
        let names = project
            .mixer
            .iter()
            .filter_map(|m| {
                let n = m.name.as_deref().filter(|s| !s.trim().is_empty())?;
                Some((usize::from(m.index), Self::sanitize(n)))
            })
            .collect();
        StemWriter { dir: dir.to_path_buf(), base, names, rate, include_master, tracks: Vec::new(), dir_created: false }
    }

    fn wav_header(rate: u32, data_bytes: u32) -> [u8; 44] {
        let mut h = [0u8; 44];
        h[0..4].copy_from_slice(b"RIFF");
        h[4..8].copy_from_slice(&data_bytes.saturating_add(36).to_le_bytes());
        h[8..12].copy_from_slice(b"WAVE");
        h[12..16].copy_from_slice(b"fmt ");
        h[16..20].copy_from_slice(&16u32.to_le_bytes());
        h[20..22].copy_from_slice(&3u16.to_le_bytes()); // IEEE float
        h[22..24].copy_from_slice(&2u16.to_le_bytes()); // stereo
        h[24..28].copy_from_slice(&rate.to_le_bytes());
        h[28..32].copy_from_slice(&(rate * 8).to_le_bytes());
        h[32..34].copy_from_slice(&8u16.to_le_bytes());
        h[34..36].copy_from_slice(&32u16.to_le_bytes());
        h[36..40].copy_from_slice(b"data");
        h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
        h
    }

    fn init_tracks(&mut self, count: usize) -> Result<(), String> {
        use std::io::Write;
        if !self.dir_created {
            std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
            self.dir_created = true;
        }
        let mut used = std::collections::HashSet::<String>::new();
        for t in 0..count {
            let raw_name = self
                .names
                .iter()
                .find(|(idx, _)| *idx == t)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| if t == 0 { "Master".into() } else { format!("Track {t}") });
            let mut fname = format!("{} - {raw_name}.wav", self.base);
            if !used.insert(fname.to_ascii_lowercase()) {
                fname = format!("{} - {raw_name} ({t}).wav", self.base);
                used.insert(fname.to_ascii_lowercase());
            }
            let path = self.dir.join(fname);
            let writer = if t == 0 && !self.include_master {
                None
            } else {
                let file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let mut w = std::io::BufWriter::with_capacity(16 * 1024, file);
                w.write_all(&Self::wav_header(self.rate, 0)).map_err(|e| format!("{}: {e}", path.display()))?;
                Some(w)
            };
            self.tracks.push(StemTrack { index: t, path, writer, bytes: 0, peak: 0.0 });
        }
        Ok(())
    }

    fn push(&mut self, chunks: Vec<Vec<f32>>) -> Result<(), String> {
        use std::io::Write;
        if self.tracks.is_empty() && !chunks.is_empty() {
            self.init_tracks(chunks.len())?;
        }
        for (st, audio) in self.tracks.iter_mut().zip(chunks.into_iter()) {
            let Some(w) = st.writer.as_mut() else { continue };
            if audio.is_empty() {
                continue;
            }
            let mut bytes = Vec::with_capacity(audio.len() * 4);
            for s in audio {
                let a = s.abs();
                if a > st.peak {
                    st.peak = a;
                }
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            w.write_all(&bytes).map_err(|e| format!("{}: {e}", st.path.display()))?;
            st.bytes += bytes.len() as u64;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), String> {
        use std::io::{Seek, SeekFrom, Write};
        let mut count = 0usize;
        for st in &mut self.tracks {
            let Some(mut w) = st.writer.take() else { continue };
            if st.bytes == 0 || st.peak < STEM_SILENT {
                drop(w);
                let _ = std::fs::remove_file(&st.path);
                continue;
            }
            let data_bytes = u32::try_from(st.bytes).map_err(|_| format!("{}: WAV exceeds 4 GB limit", st.path.display()))?;
            w.flush().map_err(|e| format!("{}: {e}", st.path.display()))?;
            let mut file = w.into_inner().map_err(|e| format!("{}: {e}", st.path.display()))?;
            file.seek(SeekFrom::Start(0)).map_err(|e| format!("{}: {e}", st.path.display()))?;
            file.write_all(&Self::wav_header(self.rate, data_bytes)).map_err(|e| format!("{}: {e}", st.path.display()))?;
            file.flush().map_err(|e| format!("{}: {e}", st.path.display()))?;
            eprintln!("STEM {:>3} peak={:.3} -> {}", st.index, st.peak, st.path.display());
            count += 1;
        }
        eprintln!("STEMS {count} written to {}", self.dir.display());
        Ok(())
    }

    fn abort(mut self) {
        for st in &mut self.tracks {
            if let Some(w) = st.writer.take() {
                drop(w);
                let _ = std::fs::remove_file(&st.path);
            }
        }
    }
}

/// What plays each channel and mixer slot: the hosted plugin (name, format) or the engine.
fn report(ses: &crate::session::Session) { // This code is a part of L e m o n S t u d i o.
    let p = &ses.project;
    for (row, c) in p.channels.iter().enumerate() {
        if matches!(c.kind, ChannelKind::Automation | ChannelKind::Layer) {
            continue;
        }
        let who = match ses.plugins.descriptor(row) {
            Some(d) => format!("{} ({})", d.name, crate::plugins::format_name(d.format)),
            None => "engine".into(),
        };
        let what = c.plugin.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| format!("{:?}", c.kind));
        eprintln!(
            "CH {row:>3} {:<28} {:<26} -> {who} [mx={} en={} vol={:.2}]",
            c.name.clone().unwrap_or_default(),
            what,
            c.mixer_track,
            c.enabled,
            c.volume
        );
    }
    if std::env::var_os("OS_DIAG").is_some() {
        eprintln!("DIAG main_volume={:?} arrangements={}", p.main_volume, p.arrangements.len());
        for (row, c) in p.channels.iter().enumerate().take(4) {
            let sp = c.sample_path.as_deref().unwrap_or("");
            let load_info = if sp.is_empty() {
                "none".into()
            } else {
                let res = os_engine::sample::load(std::path::Path::new(sp));
                match res {
                    Ok(s) => format!("OK frames={} rate={}", s.frames(), s.rate),
                    Err(e) => format!("ERR {e}"),
                }
            };
            eprintln!(
                "DIAG CH {row} sample={sp:?} load={load_info} stretch={:?} vol={:.3} en={} mx={}",
                c.sound.stretch_time(),
                c.volume,
                c.enabled,
                c.mixer_track
            );
            for a in &p.arrangements {
                for cl in a.clips.iter().filter(|cl| cl.source == os_model::ClipSource::Channel(row as u16)) {
                    let tr_en = a.tracks.get(usize::from(cl.track)).map(|t| t.enabled);
                    eprintln!(
                        "  CLIP arr={} pos={} len={} trk={} trk_en={tr_en:?} muted={} win={:?}",
                        a.number, cl.position, cl.length, cl.track, cl.muted, cl.window
                    );
                }
            }
        }
        // También revisar si hay clips apuntando a CH 1/2 en cualquier arrangement o canales extra de _LENTITO_
        for (row, c) in p.channels.iter().enumerate().skip(4) {
            if c.sample_path.as_deref().is_some_and(|s| s.to_ascii_lowercase().contains("lentito")) {
                eprintln!("DIAG EXTRA CH {row} name={:?} path={:?} mx={} en={}", c.name, c.sample_path, c.mixer_track, c.enabled);
            }
        }
    }
    for m in p.mixer.iter().filter(|m| m.index <= 15 || !m.enabled || !m.slots_enabled) {
        if m.index <= 15 || m.name.is_some() || m.slots.iter().any(|s| s.is_some()) {
            eprintln!(
                "MIX {:>3} {:<24} en={} vol={:.2} fx={} routes={:?}",
                m.index,
                m.name.clone().unwrap_or_default(),
                m.enabled,
                m.volume.unwrap_or(0.8),
                m.slots_enabled,
                m.routes
            );
        }
    }
    for m in &p.mixer {
        for (k, s) in m.slots.iter().enumerate() {
            let Some(s) = s else { continue };
            let who = match ses.plugins.descriptor(crate::plugins::fx_key(m.index, k as u8)) {
                Some(d) => format!("{} ({})", d.name, crate::plugins::format_name(d.format)),
                None if os_engine::effects::from_slot(&s.name, &s.state, 44100).is_some() => "engine".into(),
                None => "nothing (sound passes)".into(),
            };
            eprintln!("FX {:>3}.{k} {:<26} -> {who}", m.index, s.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Renders `OS_RENDER_FLP` into `OS_RENDER_OUT`:
    /// `OS_RENDER_FLP=<project.flp> OS_RENDER_OUT=<out.wav> cargo test -p os-app --lib render_project -- --ignored --nocapture`.
    /// With `OS_RENDER_SCAN=1` it scans and loads plugin files in-process: run it alone, in its own process.
    #[test]
    #[ignore]
    fn render_project() {
        let (Some(flp), Some(out)) = (std::env::var_os("OS_RENDER_FLP"), std::env::var_os("OS_RENDER_OUT")) else {
            eprintln!("set OS_RENDER_FLP and OS_RENDER_OUT");
            return;
        };
        let env = |k: &str| std::env::var(k).ok();
        let o = Opts {
            rate: env("OS_RENDER_RATE").and_then(|s| s.parse().ok()).unwrap_or(44100),
            hosted: if env("OS_RENDER_SCAN").is_some_and(|s| s == "1") { Hosted::ScanNow } else { Hosted::Builtin },
            seconds: env("OS_RENDER_SECS").and_then(|s| s.parse().ok()),
            from: env("OS_RENDER_FROM").and_then(|s| s.parse().ok()).unwrap_or(0),
            ..Opts::new(flp.into(), out.into())
        };
        render(&o).expect("render");
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_are_read() {
        let o = parse(&args(&["song.flp", "out.wav", "--rate", "48000", "--seconds", "12.5", "--from", "96", "--builtin-only"])).unwrap();
        assert_eq!((o.project, o.out), (PathBuf::from("song.flp"), PathBuf::from("out.wav")));
        assert_eq!((o.rate, o.seconds, o.from, o.hosted), (48000, Some(12.5), 96, Hosted::Builtin));
        let d = parse(&args(&["a.flp", "b.wav"])).unwrap();
        assert_eq!((d.rate, d.seconds, d.from, d.hosted), (44100, None, 0, Hosted::LastScan));
    }

    #[test]
    fn bad_options_are_refused() {
        assert!(parse(&args(&["a.flp"])).is_err());
        assert!(parse(&args(&["a.flp", "b.wav", "c.wav"])).is_err());
        assert!(parse(&args(&["a.flp", "b.wav", "--rate"])).is_err());
        assert!(parse(&args(&["a.flp", "b.wav", "--rate", "fast"])).is_err());
        assert!(parse(&args(&["a.flp", "b.wav", "--rate", "100"])).is_err());
        assert!(parse(&args(&["a.flp", "b.wav", "--loud"])).is_err());
    }

    /// A project written from the model renders to a WAV of the song's length, with no window and no device.
    #[test]
    fn renders_a_project_file() {
        let dir = std::env::temp_dir().join(format!("lemon-render-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (flp, out) = (dir.join("song.flp"), dir.join("song.wav"));
        let file = os_flp::project::create(&crate::projects::test_project()).expect("create");
        std::fs::write(&flp, file.to_bytes().expect("bytes")).unwrap();
        let o = Opts { hosted: Hosted::Builtin, seconds: Some(2.0), ..Opts::new(flp, out.clone()) };
        render(&o).expect("render");
        let wav = std::fs::read(&out).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert!(wav.len() > 44, "the file holds audio");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Lemon Sampler channel on a short sample with a sustain loop (a single-cycle wave, as MicrO_5.wav) and no
    /// volume envelope plays the loop for the note's length and goes quiet once the note ends.
    // spec: audio/sampler.md "The end of a voice"
    #[test]
    fn a_looping_sample_stops_at_its_notes_end() {
        use os_model::{Arrangement, Clip, ClipSource, Note, Pattern};
        let dir = std::env::temp_dir().join(format!("lemon-render-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (flp, out, sample) = (dir.join("loop.flp"), dir.join("loop.wav"), dir.join("cycle.wav"));
        // 550 frames of 16-bit mono at 44.1 kHz with a `smpl` loop over the whole file.
        let frames = 550u32;
        let data: Vec<u8> = (0..frames).flat_map(|i| (if i < frames / 2 { 12000i16 } else { -12000 }).to_le_bytes()).collect();
        let mut smpl = vec![0u8; 36];
        smpl[28..32].copy_from_slice(&1u32.to_le_bytes());
        for v in [0u32, 0, 0, frames - 1, 0, 0] {
            smpl.extend(v.to_le_bytes());
        }
        let mut b = Vec::new();
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        for v in [1u16, 1] {
            b.extend(v.to_le_bytes());
        }
        b.extend(44100u32.to_le_bytes());
        b.extend((44100u32 * 2).to_le_bytes());
        for v in [2u16, 16] {
            b.extend(v.to_le_bytes());
        }
        for (id, body) in [(b"data", &data), (b"smpl", &smpl)] {
            b.extend(id);
            b.extend((body.len() as u32).to_le_bytes());
            b.extend(body);
        }
        let mut wav = b"RIFF".to_vec();
        wav.extend((b.len() as u32).to_le_bytes());
        wav.extend(b);
        std::fs::write(&sample, wav).unwrap();

        let mut p = crate::projects::test_project();
        p.channels.truncate(1);
        p.channels[0].sample_path = Some(sample.to_string_lossy().into_owned());
        // One beat (96 ticks at 130 BPM: about 0.46 s).
        p.patterns = vec![Pattern { number: 1, notes: vec![Note { length: 96, key: 60, ..Note::step(0, 0) }], ..Pattern::default() }];
        p.arrangements = vec![Arrangement { number: 1, clips: vec![Clip::new(0, 384, 0, ClipSource::Pattern(1))], ..Default::default() }];
        let file = os_flp::project::create(&p).expect("create");
        std::fs::write(&flp, file.to_bytes().expect("bytes")).unwrap();
        render(&Opts { hosted: Hosted::Builtin, seconds: Some(1.5), ..Opts::new(flp, out.clone()) }).expect("render");
        // Its Lemon Sampler is destroyed before the render returns, not left for the process's exit (where a plugin
        // that joins its own thread aborted a finished command-line render).
        assert_eq!(crate::plugins::retired_count(), 0, "a render destroys the instances it hosted");

        let wav = std::fs::read(&out).unwrap();
        let at = wav.windows(4).position(|w| w == b"data").expect("data chunk") + 8;
        let audio: Vec<f32> = wav[at..].chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        let peak = |from: f64, to: f64| audio[(from * 44100.0) as usize * 2..(to * 44100.0) as usize * 2].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        // The sample alone lasts 12 ms: still sounding at 0.3 s is the loop.
        assert!(peak(0.25, 0.4) > 0.05, "the loop plays for the note: {}", peak(0.25, 0.4));
        assert!(peak(0.7, 1.4) < 1e-4, "quiet after the note's end: {}", peak(0.7, 1.4));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
