//! Re-voicing an audio or video file in another voice, for the `/dubba` command.
//!
//! `ffmpeg` takes the sound out of the uploaded file, `ElevenLabs` changes the
//! voice in it, and when the file was a video `ffmpeg` puts the new sound back on
//! the picture.

use crate::{
    AppResult,
    http::http,
    tts::{MAX_VOICE_CHANGE_SECONDS, TtsManager},
};
use miette::Diagnostic;
use serde::Deserialize;
use snafu::{ResultExt as _, Snafu, ensure};
use std::{io, path::Path};
use tempfile::tempdir;
use tokio::{fs, process::Command};
use tracing::warn;

/// The video codecs kept as they are in the finished MP4. Any other codec is
/// re-encoded, since it would not play in an MP4 in the Discord client.
const KEPT_VIDEO_CODECS: [&str; 4] = ["h264", "hevc", "av1", "vp9"];

/// A finished dub, ready to attach.
#[derive(Debug)]
pub struct Dubbed {
    /// The bytes of the finished file.
    pub media: Vec<u8>,
    /// The file extension matching the format of `media`.
    pub extension: &'static str,
}

/// What `ffprobe` reports about a media file.
#[derive(Debug, Deserialize)]
struct Probe {
    /// The streams in the file.
    #[serde(default)]
    streams: Vec<Stream>,
    /// The file as a whole.
    #[serde(default)]
    format: Format,
}

/// One stream of a media file.
#[derive(Debug, Deserialize)]
struct Stream {
    /// The kind of stream, such as `audio` or `video`.
    #[serde(default)]
    codec_type: String,
    /// The codec the stream is encoded with.
    #[serde(default)]
    codec_name: String,
    /// The roles the stream has in the file.
    #[serde(default)]
    disposition: Disposition,
}

/// The roles a stream has in its file.
#[derive(Debug, Default, Deserialize)]
struct Disposition {
    /// `1` when the stream is a still cover image, such as an MP3's album art.
    #[serde(default)]
    attached_pic: u8,
}

/// The properties of a media file as a whole.
#[derive(Debug, Default, Deserialize)]
struct Format {
    /// The length in seconds, as a decimal number.
    duration: Option<String>,
}

impl Probe {
    /// Whether the file has any sound.
    fn has_audio(&self) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.codec_type == "audio")
    }

    /// The codec of the file's moving picture, or `None` for a pure audio file,
    /// with or without cover art.
    fn video_codec(&self) -> Option<&str> {
        self.streams
            .iter()
            .find(|stream| stream.codec_type == "video" && stream.disposition.attached_pic == 0)
            .map(|stream| stream.codec_name.as_str())
    }

    /// The length of the file in seconds, when known.
    fn seconds(&self) -> Option<f64> {
        self.format.duration.as_deref()?.parse().ok()
    }
}

/// Downloads the file at `url`.
pub async fn download(url: &str) -> Result<Vec<u8>, DubError> {
    let response = http()
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context(DownloadSnafu)?;
    Ok(response.bytes().await.context(DownloadSnafu)?.to_vec())
}

/// Changes the voice in the audio or video file `source` to `voice_id`, giving an
/// MP3 for audio and an MP4 for video.
///
/// A file that cannot be dubbed, or a video larger than `size_limit` bytes, fails
/// before anything is sent to `ElevenLabs`, so it costs nothing.
pub async fn dub(
    manager: &TtsManager,
    source: &[u8],
    voice_id: &str,
    size_limit: usize,
) -> AppResult<Dubbed> {
    let workspace = tempdir().context(WorkspaceSnafu)?;
    let source_path = workspace.path().join("source");
    fs::write(&source_path, source)
        .await
        .context(WorkspaceSnafu)?;

    let probed = probe(&source_path).await?;
    ensure!(probed.has_audio(), NoAudioSnafu);
    let video_codec = probed.video_codec();
    ensure!(
        video_codec.is_none() || source.len() <= size_limit,
        TooLargeSnafu
    );

    let speech = extract_audio(&source_path, &workspace.path().join("speech.flac")).await?;
    let voiced = manager.change_voice(speech, voice_id).await?;
    let Some(codec) = video_codec else {
        return Ok(Dubbed {
            media: voiced,
            extension: "mp3",
        });
    };

    let voiced_path = workspace.path().join("voiced.mp3");
    fs::write(&voiced_path, voiced)
        .await
        .context(WorkspaceSnafu)?;
    let dubbed_path = workspace.path().join("dubbed.mp4");
    let media = replace_audio(&source_path, codec, &voiced_path, &dubbed_path).await?;
    ensure!(media.len() <= size_limit, TooLargeSnafu);
    Ok(Dubbed {
        media,
        extension: "mp4",
    })
}

/// Reads the streams and length of the media file at `path`.
async fn probe(path: &Path) -> Result<Probe, DubError> {
    let mut command = Command::new("ffprobe");
    command
        .args(["-v", "error", "-of", "json", "-show_entries"])
        .arg("stream=codec_type,codec_name:stream_disposition=attached_pic:format=duration")
        .arg(path);
    let report = run(&mut command).await?;
    serde_json::from_slice(&report).context(ReportSnafu)
}

/// Extracts the sound of the file at `source` as FLAC, written to `target` and
/// returned, failing when it is longer than `ElevenLabs` accepts.
///
/// `ElevenLabs` only reads certain formats, up to 50 MB. FLAC is one of them, and
/// five minutes of it in 48 kHz mono stays below that even uncompressed.
async fn extract_audio(source: &Path, target: &Path) -> Result<Vec<u8>, DubError> {
    // one second past the limit is enough to tell that a file is too long. the
    // length is read from the result since some files, such as browser
    // recordings, do not state their own
    let cutoff = MAX_VOICE_CHANGE_SECONDS.saturating_add(1).to_string();
    let mut command = ffmpeg();
    command
        .arg("-i")
        .arg(source)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "48000"])
        .args(["-sample_fmt", "s16", "-t", &cutoff, "-f", "flac"])
        .arg(target);
    run(&mut command).await?;

    let seconds = probe(target).await?.seconds().unwrap_or_default();
    ensure!(seconds <= f64::from(MAX_VOICE_CHANGE_SECONDS), TooLongSnafu);
    fs::read(target).await.context(WorkspaceSnafu)
}

/// Puts the sound at `audio` on the picture of the video at `source`, which is
/// encoded with `codec`, as an MP4 written to `target` and returned.
///
/// The changed voice speaks at its own pace, so the two may differ in length.
/// Neither is cut to fit the other.
async fn replace_audio(
    source: &Path,
    codec: &str,
    audio: &Path,
    target: &Path,
) -> Result<Vec<u8>, DubError> {
    let mut command = ffmpeg();
    command.arg("-i").arg(source).arg("-i").arg(audio);
    command.args(["-map", "0:V:0", "-map", "1:a:0"]);
    if KEPT_VIDEO_CODECS.contains(&codec) {
        command.args(["-c:v", "copy"]);
    } else {
        // yuv420p is the only pixel format that plays everywhere, and it needs
        // even dimensions
        command.args(["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
        command.args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2"]);
    }
    command
        .args(["-c:a", "aac", "-b:a", "128k"])
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(target);
    run(&mut command).await?;
    fs::read(target).await.context(WorkspaceSnafu)
}

/// An `ffmpeg` command that only prints errors and never asks for input.
fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-v", "error", "-nostdin"]);
    command
}

/// Runs `command` to completion and returns what it printed.
async fn run(command: &mut Command) -> Result<Vec<u8>, DubError> {
    let output = command
        .kill_on_drop(true)
        .output()
        .await
        .context(LaunchSnafu)?;
    if !output.status.success() {
        warn!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
        return UnreadableSnafu.fail();
    }
    Ok(output.stdout)
}

/// All errors that can happen when dubbing a file.
#[derive(Debug, Snafu, Diagnostic)]
pub enum DubError {
    /// Downloading the uploaded file from Discord failed.
    #[snafu(display("Kunde inte hämta filen"))]
    #[diagnostic(help("Discord kan ha tappat bort den."), code(dub::download))]
    Download {
        /// The source of the error.
        source: reqwest::Error,
    },
    /// Reading or writing a temporary file failed.
    #[snafu(display("Kunde inte spara en tillfällig fil"))]
    #[diagnostic(help("Disken kan vara full."), code(dub::workspace))]
    Workspace {
        /// The source of the error.
        source: io::Error,
    },
    /// `ffmpeg` or `ffprobe` could not be started.
    #[snafu(display("Kunde inte starta ffmpeg"))]
    #[diagnostic(help("Kontrollera att ffmpeg är installerat."), code(dub::launch))]
    Launch {
        /// The source of the error.
        source: io::Error,
    },
    /// The report from `ffprobe` could not be parsed.
    #[snafu(display("Kunde inte tolka svaret från ffprobe"))]
    #[diagnostic(help("Prova en annan fil."), code(dub::report))]
    Report {
        /// The source of the error.
        source: serde_json::Error,
    },
    /// `ffmpeg` could not process the file.
    #[snafu(display("Kunde inte läsa filen"))]
    #[diagnostic(
        help("Det måste vara en hel ljud- eller videofil."),
        code(dub::unreadable)
    )]
    Unreadable,
    /// The file has no sound.
    #[snafu(display("Filen har inget ljud"))]
    #[diagnostic(help("Prova en fil där någon pratar."), code(dub::no_audio))]
    NoAudio,
    /// The sound is longer than `ElevenLabs` accepts.
    #[snafu(display("Filen är för lång"))]
    #[diagnostic(help("Den får vara högst fem minuter."), code(dub::too_long))]
    TooLong,
    /// The video is larger than Discord lets the bot upload.
    #[snafu(display("Videon är för stor för att skicka tillbaka"))]
    #[diagnostic(help("Prova en kortare eller mindre video."), code(dub::too_large))]
    TooLarge,
}

impl DubError {
    /// Whether retrying with the same file might succeed.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Download { .. })
    }
}

/// Tests for the media handling around a dub, run against the real `ffmpeg`.
#[cfg(test)]
mod tests {
    use super::{DubError, Dubbed, Probe, download, dub, extract_audio, probe, replace_audio, run};
    use crate::{
        AppResult,
        error::AppError,
        tts::{TtsError, TtsManager, TtsSettings},
    };
    use std::path::Path;
    use tempfile::{TempDir, tempdir};
    use tokio::{fs, process::Command};

    /// Two seconds of tone.
    const TONE: &str = "sine=duration=2";
    /// Two seconds of moving picture with odd dimensions.
    const PICTURE: &str = "testsrc=duration=2:size=65x49:rate=10";

    /// Creates a workspace holding a `source` file generated from the `inputs`
    /// filters with the given output arguments, or `None` when that failed.
    async fn generated(inputs: &[&str], output: &[&str]) -> Option<TempDir> {
        let workspace = tempdir().ok()?;
        let mut command = Command::new("ffmpeg");
        command.args(["-v", "error", "-nostdin"]);
        for input in inputs {
            command.args(["-f", "lavfi", "-i", input]);
        }
        command.args(output).arg(workspace.path().join("source"));
        run(&mut command).await.ok()?;
        Some(workspace)
    }

    /// Dubs the workspace's `source` file without an API key, so a file that is
    /// fine to dub gets as far as [`TtsError::MissingApiKey`].
    async fn dub_without_key(workspace: &TempDir, size_limit: usize) -> AppResult<Dubbed> {
        let source = fs::read(workspace.path().join("source"))
            .await
            .unwrap_or_default();
        let manager = TtsManager::new(TtsSettings::default());
        dub(&manager, &source, "voice", size_limit).await
    }

    /// Whether `result` is a file that was accepted and then stopped by the
    /// missing API key.
    const fn reached_elevenlabs(result: &AppResult<Dubbed>) -> bool {
        matches!(
            result,
            Err(AppError::Tts {
                source: TtsError::MissingApiKey
            })
        )
    }

    /// Replaces the sound of the workspace's `source` video with three seconds of
    /// tone, returning the bytes and the probe of the result.
    async fn revoiced(workspace: &Path) -> Option<(Vec<u8>, Probe)> {
        let source = workspace.join("source");
        let audio = workspace.join("voiced.mp3");
        let mut command = Command::new("ffmpeg");
        command
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=3"])
            .arg(&audio);
        run(&mut command).await.ok()?;
        let target = workspace.join("dubbed.mp4");
        let codec = probe(&source).await.ok()?.video_codec()?.to_owned();
        let media = replace_audio(&source, &codec, &audio, &target).await.ok()?;
        Some((media, probe(&target).await.ok()?))
    }

    /// A format `ElevenLabs` does not read comes out as FLAC of the same length.
    #[tokio::test]
    async fn extraction_converts_an_unsupported_format() {
        let made = generated(&[TONE], &["-c:a", "wmav2", "-f", "asf"]).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        let target = workspace.path().join("speech.flac");
        let extracted = extract_audio(&workspace.path().join("source"), &target).await;
        assert!(
            extracted.is_ok_and(|bytes| bytes.starts_with(b"fLaC")),
            "the sound is returned as FLAC"
        );
        let seconds = probe(&target)
            .await
            .ok()
            .and_then(|report| report.seconds());
        assert!(
            seconds.is_some_and(|length| (1.9_f64..2.2_f64).contains(&length)),
            "the length is kept, got {seconds:?}"
        );
    }

    /// A file of exactly five minutes is accepted and a longer one is not.
    #[tokio::test]
    async fn files_over_five_minutes_are_rejected() {
        let longest = generated(&["sine=duration=300"], &["-f", "flac"]).await;
        assert!(longest.is_some(), "the five minute sample is generated");
        let Some(accepted) = longest else { return };
        assert!(
            reached_elevenlabs(&dub_without_key(&accepted, 0).await),
            "five minutes is accepted"
        );

        let longer = generated(&["sine=duration=302"], &["-f", "flac"]).await;
        assert!(longer.is_some(), "the longer sample is generated");
        let Some(rejected) = longer else { return };
        assert!(
            matches!(
                dub_without_key(&rejected, 0).await,
                Err(AppError::Dub {
                    source: DubError::TooLong
                })
            ),
            "more than five minutes is rejected"
        );
    }

    /// A video has to fit the upload limit, which does not apply to audio since
    /// only the new sound is sent back.
    #[tokio::test]
    async fn only_videos_are_held_to_the_upload_limit() {
        let made = generated(&[PICTURE, TONE], &["-f", "matroska"]).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        let size = fs::read(workspace.path().join("source"))
            .await
            .map_or(0, |bytes| bytes.len());
        assert!(
            reached_elevenlabs(&dub_without_key(&workspace, size).await),
            "a video of exactly the limit is accepted"
        );
        assert!(
            matches!(
                dub_without_key(&workspace, size.saturating_sub(1)).await,
                Err(AppError::Dub {
                    source: DubError::TooLarge
                })
            ),
            "a larger video is rejected"
        );
    }

    /// A video without sound and a file that is not media are told apart.
    #[tokio::test]
    async fn files_without_sound_are_rejected() {
        let made = generated(&[PICTURE], &["-f", "matroska"]).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        assert!(
            matches!(
                dub_without_key(&workspace, usize::MAX).await,
                Err(AppError::Dub {
                    source: DubError::NoAudio
                })
            ),
            "a silent video has nothing to dub"
        );

        let wrote = fs::write(workspace.path().join("source"), "bara text").await;
        assert!(wrote.is_ok(), "the text file is written");
        assert!(
            matches!(
                dub_without_key(&workspace, usize::MAX).await,
                Err(AppError::Dub {
                    source: DubError::Unreadable
                })
            ),
            "a text file is not media"
        );
    }

    /// Cover art does not make an audio file a video.
    #[tokio::test]
    async fn cover_art_is_not_a_video() {
        let streams = ["-map", "0:v", "-map", "1:a", "-frames:v", "1"];
        let encoding = ["-c:v", "png", "-f", "mp3"];
        let made = generated(&[PICTURE, TONE], &[streams.as_slice(), &encoding].concat()).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        let probed = probe(&workspace.path().join("source")).await;
        assert!(
            probed
                .as_ref()
                .is_ok_and(|report| report.streams.len() == 2 && report.has_audio()),
            "the sample has both sound and cover art"
        );
        assert!(
            probed.is_ok_and(|report| report.video_codec().is_none()),
            "the cover art is not taken for a picture"
        );
    }

    /// A common video codec is kept, and the longer sound is not cut off at the
    /// end of the picture.
    #[tokio::test]
    async fn revoicing_keeps_a_common_codec_and_all_sound() {
        let codecs = ["-c:v", "libvpx-vp9", "-c:a", "libopus", "-f", "webm"];
        let made = generated(&[PICTURE, TONE], &codecs).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        let result = revoiced(workspace.path()).await;
        assert!(result.is_some(), "the sound is replaced");
        let Some((media, probed)) = result else {
            return;
        };
        assert_eq!(
            media.get(4..8),
            Some(b"ftyp".as_slice()),
            "the result is an MP4"
        );
        assert_eq!(probed.video_codec(), Some("vp9"), "the picture is copied");
        assert!(probed.has_audio(), "the result has sound");
        let seconds = probed.seconds();
        assert!(
            seconds.is_some_and(|length| (2.9_f64..3.2_f64).contains(&length)),
            "the three seconds of sound are kept, got {seconds:?}"
        );
    }

    /// A codec that does not play in an MP4 is re-encoded, odd dimensions and all.
    #[tokio::test]
    async fn revoicing_reencodes_an_uncommon_codec() {
        let codecs = ["-c:v", "libvpx", "-c:a", "libopus", "-f", "webm"];
        let made = generated(&[PICTURE, TONE], &codecs).await;
        assert!(made.is_some(), "the sample is generated");
        let Some(workspace) = made else { return };
        let result = revoiced(workspace.path()).await;
        assert!(
            result.is_some_and(|(_, probed)| probed.video_codec() == Some("h264")),
            "the picture is re-encoded as H.264"
        );
    }

    /// A failed download is reported, and is the one failure worth retrying.
    #[tokio::test]
    async fn only_a_failed_download_is_retryable() {
        let failed = download("inte en länk").await;
        assert!(
            failed.is_err_and(|error| error.retryable()),
            "a failed download may work the next time"
        );
        assert!(
            !DubError::TooLong.retryable(),
            "the same file stays too long"
        );
    }
}
