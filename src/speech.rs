//! Text to speech with the voice the system already has: Windows' built-in one, Piper (see
//! `install-voice.sh`), `flite` or `espeak-ng` on Linux. Works offline. The result is a WAV that `sound.rs` plays like any other sound.

use crate::ffi::HANDLE;
use std::sync::{Arc, Mutex};

/// The last finished job; its WAV is `None` when the system has no usable voice.
pub type Inbox = Arc<Mutex<Option<Option<Vec<u8>>>>>;

/// Speak `text` with a `male` or female voice into a WAV on a short-lived thread, put it in `inbox` and wake the app.
pub fn spawn(hwnd: HANDLE, inbox: Inbox, text: String, male: bool) {
    let _ = std::thread::Builder::new().name("speech".into()).stack_size(512 * 1024).spawn(move || {
        let wav = synthesize(&text, male);
        *inbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(wav);
        post(hwnd);
    });
}

#[cfg(windows)]
fn post(hwnd: HANDLE) {
    unsafe { crate::ffi::PostMessageW(hwnd, crate::win::WM_APP_SPEECH, 0, 0) };
}

#[cfg(target_os = "linux")]
fn post(_: HANDLE) {
    crate::linux::post(crate::win::WM_APP_SPEECH, 0, 0);
}

#[cfg(windows)]
fn synthesize(text: &str, male: bool) -> Option<Vec<u8>> {
    use windows::core::{Interface, HSTRING};
    use windows::Foundation::IAsyncOperation;
    use windows::Media::SpeechSynthesis::{SpeechSynthesizer, VoiceGender, VoiceInformation};
    use windows::Storage::Streams::DataReader;
    unsafe { crate::ffi::CoInitializeEx(std::ptr::null_mut(), 0) }; // multithreaded apartment
    let synth = SpeechSynthesizer::new().ok()?;
    // The sentences are English: an English voice of the wanted gender, else any English voice.
    let english = |lang: windows::core::Result<HSTRING>| lang.is_ok_and(|l| l.to_string().to_ascii_lowercase().starts_with("en"));
    let wanted = if male { VoiceGender::Male } else { VoiceGender::Female };
    let fits = |v: &VoiceInformation| v.Gender().is_ok_and(|g| g == wanted);
    // The default voice first, so that it is kept where it fits.
    let mut voices: Vec<VoiceInformation> = synth.Voice().into_iter().collect();
    if let Ok(all) = SpeechSynthesizer::AllVoices() {
        voices.extend(all);
    }
    voices.retain(|v| english(v.Language()));
    if let Some(voice) = voices.iter().find(|v| fits(v)).or(voices.first()) {
        let _ = synth.SetVoice(voice);
    }
    let stream = synth.SynthesizeTextToStreamAsync(&HSTRING::from(text)).ok()?.get().ok()?;
    let size = u32::try_from(stream.Size().ok()?).ok()?;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0).ok()?).ok()?;
    // This operation has a type of its own, without the blocking `get`.
    let load: IAsyncOperation<u32> = reader.LoadAsync(size).ok()?.cast().ok()?;
    let read = load.get().ok()?;
    let mut wav = vec![0u8; read as usize];
    reader.ReadBytes(&mut wav).ok()?;
    Some(wav)
}

#[cfg(target_os = "linux")]
fn synthesize(text: &str, male: bool) -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};
    if let Some(wav) = piper(text, male) {
        return Some(wav);
    }
    // The more natural voice first: flite's is built from recorded speech, espeak's is synthetic.
    let flite = if male { "rms" } else { "slt" };
    let espeak = if male { "en-us" } else { "en-us+f3" };
    let programs: [(&str, &[&str]); 3] = [
        ("flite", &["-voice", flite, "-o", "/dev/stdout", "-t"]),
        ("espeak-ng", &["-v", espeak, "-s", "150", "--stdout"]),
        ("espeak", &["-v", espeak, "-s", "150", "--stdout"]),
    ];
    programs.iter().find_map(|(program, args)| {
        let out = Command::new(program).args(*args).arg(text).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        (out.status.success() && crate::sound::is_usable(&out.stdout)).then_some(out.stdout)
    })
}

/// Piper, if `install-voice.sh` put it and a voice of the wanted gender in the data folder.
#[cfg(target_os = "linux")]
fn piper(text: &str, male: bool) -> Option<Vec<u8>> {
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    let dir = data.join("NotchIsland/piper");
    let voice = dir.join(if male { "male.onnx" } else { "female.onnx" });
    if !voice.is_file() {
        return None;
    }
    let mut child = Command::new(dir.join("engine/piper"))
        .arg("--model")
        .arg(voice)
        .args(["--output_file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // One line is one sentence; closing the pipe ends the program. A failed write shows below.
    if let Some(mut input) = child.stdin.take() {
        let _ = writeln!(input, "{text}");
    }
    let out = child.wait_with_output().ok()?;
    (out.status.success() && crate::sound::is_usable(&out.stdout)).then_some(out.stdout)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Needs a voice, so not run by default: `cargo test speaks -- --ignored`.
    #[test]
    #[ignore]
    fn speaks() {
        let say = |male| super::synthesize(&crate::chime::phrase(16, 25, false), male).expect("a voice");
        let (female, male) = (say(false), say(true));
        assert_ne!(female, male);
        for (name, wav) in [("female", female), ("male", male)] {
            // espeak writes an endless size into its header, so only what is there counts.
            assert!(crate::sound::is_usable(&wav) && wav.len() > 20_000, "{name}");
            if let Some(dir) = std::env::var_os("SPEECH_OUT") {
                std::fs::write(std::path::Path::new(&dir).join(format!("{name}.wav")), wav).unwrap();
            }
        }
    }
}
