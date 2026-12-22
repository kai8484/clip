//! Short generated/embedded sound cues (independent of Windows sound schemes).
//!
//! Cues are rendered through WASAPI with loopback capture disabled for their stream, so they never
//! end up in the desktop audio of a clip.

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

/// Save confirmation cue: 16-bit mono PCM at [`RATE`], 0.5 s.
static SAVED_WAV: &[u8] = include_bytes!("../../assets/enable.wav");
const RATE: u32 = 44_100;
/// `AUDCLNT_STREAMFLAGS_PREVENT_LOOPBACK_CAPTURE` (missing from windows-rs 0.58). Windows honours it
/// for per-process loopback, which is what the recorder uses, but not for whole-endpoint loopback.
const PREVENT_LOOPBACK_CAPTURE: u32 = 0x0100_0000;

/// The clip is on disk.
pub fn play_saved(volume: u32) {
    play(scaled(&wav_samples(SAVED_WAV), volume));
}

/// The clip could not be saved: two low notes (E4 -> A3), unlike any other cue.
pub fn play_failed(volume: u32) {
    play(scaled(&make(&[(329.63, 0.14), (220.0, 0.24)]), volume));
}

/// Recording paused: two descending notes (G5 -> C5).
pub fn play_paused() {
    play(make(&[(784.0, 0.08), (523.25, 0.16)]));
}

/// Recording resumed: two ascending notes (C5 -> G5).
pub fn play_resumed() {
    play(make(&[(523.25, 0.08), (784.0, 0.16)]));
}

fn scaled(pcm: &[i16], volume: u32) -> Vec<i16> {
    let gain = volume.min(100) as f32 / 100.0;
    pcm.iter().map(|&s| (f32::from(s) * gain).round() as i16).collect()
}

/// Samples of the `data` chunk of a 16-bit PCM WAV file.
fn wav_samples(wav: &[u8]) -> Vec<i16> {
    let mut pos = 12;
    while let Some(head) = wav.get(pos..pos + 8) {
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let payload = &wav[pos + 8..(pos + 8).saturating_add(size).min(wav.len())];
        if &head[..4] == b"data" {
            return payload.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        }
        pos = (pos + 8).saturating_add(size + (size & 1));
    }
    Vec::new()
}

fn make(notes: &[(f32, f32)]) -> Vec<i16> {
    let mut pcm = Vec::new();
    for &(freq, dur) in notes {
        for i in 0..(RATE as f32 * dur) as usize {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.004).min(1.0);
            let decay = (-t * 22.0).exp();
            let s = (2.0 * std::f32::consts::PI * freq * t).sin() * 0.85
                + (2.0 * std::f32::consts::PI * freq * 2.0 * t).sin() * 0.15;
            pcm.push((s * attack * decay * 0.30 * i16::MAX as f32) as i16);
        }
    }
    pcm
}

/// Plays mono PCM on its own thread. A cue is best effort: with no output device it stays silent.
fn play(pcm: Vec<i16>) {
    if pcm.iter().all(|&s| s == 0) {
        return;
    }
    let _ = std::thread::Builder::new().name("clip-cue".into()).spawn(move || unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        // Older Windows versions reject the flag: an audible cue matters more than a clean capture.
        if render(&pcm, PREVENT_LOOPBACK_CAPTURE).is_err() {
            let _ = render(&pcm, 0);
        }
        if com {
            CoUninitialize();
        }
    });
}

/// Queues the whole cue in the endpoint buffer and blocks until it has played.
unsafe fn render(pcm: &[i16], extra_flags: u32) -> windows::core::Result<()> {
    // Leading silence lets the endpoint ramp up before audible samples arrive.
    let pad = RATE as usize / 50;
    let frames = pad + pcm.len();
    let length = std::time::Duration::from_secs_f64(frames as f64 / f64::from(RATE));
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let client: IAudioClient = devices.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
    client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY | extra_flags,
        length.as_nanos() as i64 / 100 + 500_000,
        0,
        &format,
        None,
    )?;
    let out: IAudioRenderClient = client.GetService()?;
    let queued = frames.min(client.GetBufferSize()? as usize);
    let buffer = out.GetBuffer(queued as u32)?.cast::<i16>();
    // SAFETY: WASAPI returned room for `queued` mono 16-bit frames.
    let buffer = std::slice::from_raw_parts_mut(buffer, queued);
    let (silence, sound) = buffer.split_at_mut(pad.min(queued));
    silence.fill(0);
    sound.copy_from_slice(&pcm[..sound.len()]);
    out.ReleaseBuffer(queued as u32, 0)?;
    client.Start()?;
    std::thread::sleep(length + std::time::Duration::from_millis(60));
    client.Stop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cue_decodes_and_scales() {
        let format: [u8; 2] = SAVED_WAV[22..24].try_into().unwrap();
        assert_eq!(u16::from_le_bytes(format), 1, "mono");
        assert_eq!(SAVED_WAV[24..28], RATE.to_le_bytes());
        let pcm = wav_samples(SAVED_WAV);
        let seconds = pcm.len() as f32 / RATE as f32;
        assert!((0.1..1.5).contains(&seconds), "{seconds} s");
        let peak = |v: &[i16]| v.iter().map(|s| i32::from(*s).abs()).max().unwrap();
        assert!(peak(&pcm) > 1000);
        assert!((peak(&scaled(&pcm, 50)) - peak(&pcm) / 2).abs() <= 1);
        assert_eq!(peak(&scaled(&pcm, 0)), 0);
        assert!(wav_samples(b"RIFF").is_empty());
    }
}
