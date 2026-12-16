# Ultimate Harry

Feature-packed Discord bot for AI character roleplay.

<img width="742" height="626" alt="ultimate harry feature showcase" src="https://github.com/user-attachments/assets/c38f60bf-5eee-4dc2-9dba-9f47306399c9" />

## Features

- Message "swiping"
- Message editing (with history and undo/redo per swipe)
- Message pinning (to a different channel, because of Discord's 50-pin channel
limit)
- Everything configured via slash commands
- Multiple users in a conversation
- Multiple characters in a conversation
- Model support from OpenRouter
- Optional per-model provider pinning, to force a specific OpenRouter endpoint
- TTS via ElevenLabs V4 API (V2 opt-in per voice)
- Automatically adds ElevenLabs audio tags (e.g. `[laughs]`, `[angry]`)
- Dubbing audio and video into another voice, via ElevenLabs Voice Changer V2
- User-installable TTS and dubbing commands, for using them anywhere
- Text streaming (1s intervals, due to Discord's rate limits)
- Fun statistics, per user/character
- On models without vision/hearing, hand off to a capable model that describes
the image/audio, then passes the description back
- React with a configured emoji when a user is mentioned/replied to
- Swedish user-facing text (sorry, non-speakers!)
- Probably more that I'm forgetting…

## Building

The only officially supported method of building is with
[Nix](https://nixos.org/), however there aren't really any dependencies
(besides the Rust toolchain, and `ffmpeg` on the `PATH` for `/dubba`, which the
Nix package includes). Linking does use the
[mold](https://github.com/rui314/mold) linker by default, though, so either use
that or edit the [Cargo config](.cargo/config.toml).

## Running

The officially supported method of running is with the
[flake's NixOS module](flake.nix).

Set the `TOKEN_FILE` environment variable to point to a file containing (only)
the bot's Discord token. Besides that, everything is configured through slash
commands in a Discord server the bot is in. State is found in
`./harry_database/`.

Before you can chat with characters, you have to set a global `api-nyckel`
through `/modell`.

## Usage

Configure text model, its OpenRouter provider, OpenRouter API key, temperature,
vision model, and audio model globally with `/modell`. Configure model, provider,
and temperature per character with `/gubbe modell` (pass `återställ` to drop the
character's own settings and fall back to the global ones). Configure ElevenLabs
API key, global default voice, global default ElevenLabs model (Eleven v4), and
the audio tag model with `/tal`.

Optional settings are removed by passing `ingen` as their value: the provider,
vision model, and audio model in `/modell`, the model and provider in `/gubbe
modell`, the default voice and tag model in `/tal`, and a character's voice and
color in `/gubbe röst` and `/gubbe färg`.

The provider is optional. Left unset, OpenRouter load balances the model across
every provider serving it. Setting one pins the bot to that single endpoint
(e.g. `baidu/fp8`), so the request fails outright when that endpoint is down
rather than going somewhere else. A provider belongs to one model, so switching
models drops a pin the new model does not offer, and a character on its own model
does not inherit the global pin. When a pinned provider stops serving the model,
the reply fails with an error naming the providers that do serve it, so you can
switch with `/modell` without leaving the channel.

Create, view, and delete voices with `/röst {skapa,visa,döda}` (create them on
the ElevenLabs website first). Set a character's default voice with `/gubbe
röst`. Pass `modell` to `/röst skapa` to pin one voice to another ElevenLabs
model, such as `eleven_multilingual_v2` for a voice that suits V2 better.

Create, view, update, and delete characters with  `/gubbe
{skapa,visa,ändra,döda}`. Start a new chat with `/prata`. Restore deleted
characters with `/gubbe återuppliva`. Duplicate a character with `/gubbe klona`.
Set a character's color (the strip of color on the left of the embed) with
`/gubbe färg`.

Replace the voice in an audio or video file with one created with `/röst skapa`
using `/dubba`. The file can be in any format `ffmpeg` reads, up to five minutes long.
Everyone in it gets the same voice, and music and sound effects are removed. The
new voice sets its own pace, so it can drift from the picture in a video.

Read some text via an ElevenLabs TTS voice with `/säg`. View fun statistics
with `/statistik`. Set which name the bot prepends to your messages with `/namn`
(otherwise it uses your name on Discord). Set which emoji the bot reacts with
when you're pinged/replied to using `/emoji`. Set which channel pinned messages go into
using `/fästkanal`.

On a bot's message, the previous/next buttons let you "swipe" through different
responses (pressing next on the last response generates a new one). The
undo/redo buttons let you go through the edit history of a swipe. The edit
button lets you edit the bot's message. The pin button sends the current
version of the current swipe into the configured channel. The audio button
sends a TTS voice message using the character's default voice or the global
default voice. The continue button makes the character continue writing its
message. While streaming the response, the continue button is instead a stop
button, which interrupts the bot (e.g. if it's stuck, is repeating itself). The
"Svara som…" dropdown lets you pick a character to respond to the character's
message. The "Läs upp som…" dropdown lets you pick a custom voice for TTS, or
choose automatic to have it automatically pick one (or multiple, if applicable).

## Security

On the Discord side, there is no form of authentication or permission checks,
so everyone can run every command, and can view all settings (besides API keys,
which are redacted), EXCEPT users must share a server with the bot to run
`/säg` and `/dubba`.

On the server side, everything is stored in plain text (however not
world-readable, i.e. `600`). Characters, chats, configuration, and users are
stored in `.json`s under
`./harry_database/{characters,chats,config,users}`.

## License

`AGPL-3.0-or-later`

## What's with the name?

- Ultimate: This is like the 6th rewrite of this concept, the original being
over 3 years old (2023-06-01).
- Harry: One of our first characters was a daycare worker, who was told to act
condescendingly and to infantalize the user, and generally treat them like a
dumb baby. On the fifth day of the first version, instead of writing a normal
response, it suddenly started its own long roleplay, writing as both the user
and as "Harry" in its message. After asking it 4 times who Harry was, it
introduced itself. We didn't have a (good) name for either the character or the
bot itself, so we started calling both Harry. Yes, the name comes from a
hallucination.

## Is it any good?

Yes.

## Contributing

Please contribute
