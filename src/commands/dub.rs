//! The bot's Discord slash command for dubbing a file with a character's voice.

use crate::{
    AppResult, ApplicationContext, Context,
    commands::{autocomplete, first_character_or_notify},
    dub,
    error::{SendMessageSnafu, SendResponseSnafu},
    read_aloud,
    tts::{TtsError, TtsManager, media_filename},
};
use poise::{
    CreateReply,
    serenity_prelude::{Attachment, CreateAttachment},
};
use snafu::ResultExt as _;

/// Dubbar ett ljud eller en video med en gubbes röst.
#[poise::command(slash_command, rename = "dubba")]
pub async fn dub(
    ctx: ApplicationContext<'_>,
    #[rename = "namn"]
    #[description = "Gubbens namn"]
    #[autocomplete = autocomplete]
    name: String,
    #[rename = "fil"]
    #[description = "Ljudet eller videon att dubba (högst 5 minuter)"]
    file: Attachment,
) -> AppResult {
    let Some(character) = first_character_or_notify(Context::Application(ctx), name).await? else {
        return Ok(());
    };
    let manager = TtsManager::new(ctx.data().db.tts_settings().await);
    let voice_id = manager.voice_for(&character).ok_or(TtsError::NoVoice)?;

    ctx.defer().await.context(SendResponseSnafu)?;

    let source = dub::download(&file.url).await?;
    let size_limit = usize::try_from(ctx.interaction.attachment_size_limit).unwrap_or(usize::MAX);
    let dubbed = dub::dub(&manager, &source, &voice_id, size_limit).await?;

    let filename = media_filename(
        character.name(),
        &read_aloud::requested_now(),
        dubbed.extension,
    );
    let attachment = CreateAttachment::bytes(dubbed.media, filename);
    ctx.send(CreateReply::default().attachment(attachment))
        .await
        .context(SendMessageSnafu)?;
    Ok(())
}
