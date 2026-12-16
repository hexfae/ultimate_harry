//! The bot's Discord slash command for dubbing a file in a chosen voice.

use crate::{
    AppResult, ApplicationContext,
    commands::{autocomplete_palette_voice, require_guild_member},
    dub,
    error::{SendMessageSnafu, SendResponseSnafu},
    phrases, read_aloud,
    traits::SayEphemeral as _,
    tts::{TtsManager, media_filename},
};
use poise::{
    CreateReply,
    serenity_prelude::{Attachment, CreateAttachment},
};
use snafu::ResultExt as _;
use tracing::info;

/// Dubbar ett ljud eller en video med en vald röst.
#[poise::command(
    slash_command,
    rename = "dubba",
    install_context = "User",
    interaction_context = "Guild|BotDm|PrivateChannel",
    check = "require_guild_member"
)]
pub async fn dub(
    ctx: ApplicationContext<'_>,
    #[rename = "röst"]
    #[description = "Rösten att dubba med"]
    #[autocomplete = autocomplete_palette_voice]
    name: String,
    #[rename = "fil"]
    #[description = "Ljudet eller videon att dubba (högst 5 minuter)"]
    file: Attachment,
) -> AppResult {
    let settings = ctx.data().db.tts_settings().await;
    let Some(voice) = settings.voice_named(&name) else {
        ctx.say_ephemeral(phrases::no_voice(&name))
            .await
            .context(SendMessageSnafu)?;
        return Ok(());
    };

    ctx.defer().await.context(SendResponseSnafu)?;

    let source = dub::download(&file.url).await?;
    let size_limit = usize::try_from(ctx.interaction.attachment_size_limit).unwrap_or(usize::MAX);
    let manager = TtsManager::new(settings.clone());
    let dubbed = dub::dub(&manager, &source, &voice.voice_id, size_limit).await?;

    let filename = media_filename(&voice.name, &read_aloud::requested_now(), dubbed.extension);
    let bytes = dubbed.media.len();
    let attachment = CreateAttachment::bytes(dubbed.media, filename);
    ctx.send(CreateReply::default().attachment(attachment))
        .await
        .context(SendMessageSnafu)?;
    info!(format = dubbed.extension, bytes, "dubbed a file");
    Ok(())
}
