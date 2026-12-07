//! Escribe el clip a MP4 con el Sink Writer de Media Foundation.
//! El video se copia tal cual (sin recodificar); el audio PCM se comprime a AAC.

use std::path::PathBuf;

use anyhow::Result;
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;

use super::encoder::Packet;
use crate::mf::{self, time_of, Mf, FRAME_BYTES};

pub struct Job {
    pub path: PathBuf,
    pub video_type: Vec<u8>,
    pub packets: Vec<Packet>,
    pub base: i64,
    pub frame_dur: i64,
    /// Track 1: the mixed audio (everything except the microphone if it goes on its own track).
    pub audio: Option<Vec<i16>>,
    /// Track 2: the microphone alone (only if it was chosen to save it separately).
    pub mic: Option<Vec<i16>>,
}

pub fn write(job: Job) -> Result<PathBuf> {
    let mf = Mf::init();
    let r = write_inner(&job);
    drop(mf);
    if r.is_err() {
        let _ = std::fs::remove_file(&job.path);
    } else {
        // Forma de onda y fotogramas clave listos para el editor (así abre el clip al instante).
        let wave = job.audio.as_deref().map(crate::clipcache::wave_from_pcm).unwrap_or_default();
        let kf: Vec<i64> = job.packets.iter().filter(|p| p.key).map(|p| p.pts - job.base).collect();
        crate::clipcache::save(&job.path, &wave, &kf);
    }
    r.map(|_| job.path)
}

fn write_inner(job: &Job) -> Result<()> {
    if let Some(dir) = job.path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    unsafe {
        let vtype = MFCreateMediaType()?;
        MFInitAttributesFromBlob(&vtype, &job.video_type)?;

        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.unwrap();
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;

        let url = HSTRING::from(job.path.as_os_str());
        let writer = MFCreateSinkWriterFromURL(&url, None, &attrs)?;
        let vs = writer.AddStream(&vtype)?;
        writer.SetInputMediaType(vs, &vtype, None)?;

        // Audio tracks: (writer stream, stereo samples, position in frames). The first is the mixed
        // audio; the second, if present, is the microphone alone.
        let mut tracks: Vec<(u32, &[i16], usize)> = Vec::new();
        for pcm in [job.audio.as_deref(), job.mic.as_deref()].into_iter().flatten() {
            let s = writer.AddStream(&mf::aac_type()?)?;
            writer.SetInputMediaType(s, &mf::pcm_type()?, None)?;
            tracks.push((s, pcm, 0));
        }

        writer.BeginWriting()?;

        const CHUNK: usize = 1024; // frames de audio por muestra
        let n = job.packets.len();
        let mut vi = 0usize;
        loop {
            let vt = (vi < n).then(|| job.packets[vi].pts - job.base);
            // The audio track that is furthest behind in time.
            let next = tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.2 < t.1.len() / 2)
                .min_by_key(|(_, t)| t.2)
                .map(|(i, t)| (i, time_of(t.2 as i64)));
            let write_audio = match (vt, next) {
                (None, None) => break,
                (Some(v), Some((_, a))) => a < v,
                (None, Some(_)) => true,
                (Some(_), None) => false,
            };
            if write_audio {
                let (ti, _) = next.unwrap();
                let (stream, pcm, ai) = tracks[ti];
                let total_af = pcm.len() / 2;
                let frames = CHUNK.min(total_af - ai);
                let bytes = std::slice::from_raw_parts(pcm[ai * 2..].as_ptr() as *const u8, frames * FRAME_BYTES);
                let t = time_of(ai as i64);
                let d = time_of((ai + frames) as i64) - t;
                writer.WriteSample(stream, &mf::sample(bytes, t, d)?)?;
                tracks[ti].2 = ai + frames;
            } else {
                let p = &job.packets[vi];
                let t = p.pts - job.base;
                let d = if vi + 1 < n { job.packets[vi + 1].pts - p.pts } else { job.frame_dur };
                let s = mf::sample(&p.data, t, d.max(1))?;
                if p.key {
                    s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
                }
                writer.WriteSample(vs, &s)?;
                vi += 1;
            }
        }
        writer.Finalize()?;
    }
    Ok(())
}
