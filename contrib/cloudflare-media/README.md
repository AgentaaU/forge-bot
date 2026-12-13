# Cloudflare media CDN

The project pages stream the startup video from a small Cloudflare Worker
(`forge-bot-cdn`) that reads each asset from Workers KV and serves it with HTTP
byte-range support. This directory is the deployable source for that Worker.

- Worker URL — `https://forge-bot-cdn.forge-bot-media.workers.dev`
- KV namespace — `forge-bot-media` (`418b77163d444d4db0fb1a25b45521d8`)
- Shared poster — `media/startup-poster-v6.webp`

| Narration | KV key | Bytes | SHA-256 |
| --- | --- | ---: | --- |
| English | `media/startup-v6-en.mp4` | 17,640,808 | `f3dd8beb433bff6c43f30f3c39b45ec1c8bcd73041c4aae415b84637bbf89fb7` |
| Mandarin | `media/startup-v6-zh.mp4` | 17,641,116 | `9593f7a9f77c02125e1984ed6cabf7096012ecd42fd086d614b9828ac98d0a49` |

The private Cloudflare R2 archive holds the same files under `forge-bot/media/`,
plus `startup-v6-en-voice.flac` and `startup-v6-zh-voice.flac` for remixing.
The voice-only tracks stay private. Pages serves a local copy of the poster
and downloads both MP4s for fallback playback. Keep generated audio and
video out of Git.

## Working directory and CLI version

Run every command below from this directory. The commands pin Wrangler
`4.147.0`, which is tested with the syntax shown; an unpinned `npx wrangler`
can resolve to a version with different KV subcommands and flags.

```sh
cd contrib/cloudflare-media
```

The Worker also sets the KV values' content types, so no `--content-type` flag
is passed (and recent Wrangler versions reject it).

## Credentials

The Cloudflare account credentials are not stored in this repository. Provide a
scoped API token, or the account's Global API Key plus email, through the
environment before running Wrangler. Never commit the key.

```sh
export CLOUDFLARE_API_KEY=...      # Global API Key (kept out of Git)
export CLOUDFLARE_EMAIL=...
export CLOUDFLARE_ACCOUNT_ID=1d114c565b6f8f61e6626c21bb94f404
```

## Publishing a replacement

Follow the [site guide](../../site/README.md#regenerating-the-walkthrough)
to render the master and mix both languages. The Worker marks assets
immutable for one year. Use fresh keys for every release. The example below
uses `v7` after `v6`.

Set `R2_BUCKET` to the private bucket name and configure an R2-scoped
rclone remote named `r2`. Set `voice_dir` to the directory containing the
two aligned tracks named `en.flac` and `zh.flac`.

```sh
set -eu
version=v7
archive="r2:${R2_BUCKET}/forge-bot/media"
archive_file() {
  rclone copyto --immutable "$1" "$archive/$2"
  rclone cat "$archive/$2" | cmp - "$1"
}
archive_file "$voice_dir/en.flac" "startup-$version-en-voice.flac"
archive_file "$voice_dir/zh.flac" "startup-$version-zh-voice.flac"
archive_file ../../site/media/startup.mp4 "startup-$version-en.mp4"
archive_file ../../site/media/startup-zh.mp4 "startup-$version-zh.mp4"
archive_file ../../site/media/startup-poster.webp "startup-poster-$version.webp"
```

In the same shell, upload only the public files to production KV. The
Worker already serves versioned MP4 and WebP keys without a redeploy.

```sh
publish_file() {
  npx wrangler@4.147.0 kv key put "media/$2" --path "$1" \
    --namespace-id 418b77163d444d4db0fb1a25b45521d8 --remote
}
publish_file ../../site/media/startup.mp4 "startup-$version-en.mp4"
publish_file ../../site/media/startup-zh.mp4 "startup-$version-zh.mp4"
publish_file ../../site/media/startup-poster.webp "startup-poster-$version.webp"
```

## Verifying the upload

Allow about a minute for KV propagation if a new key returns `404`.
Check that each MP4 has the expected content length and returns `206` for
the first range and `416` for the second.

```sh
cdn=https://forge-bot-cdn.forge-bot-media.workers.dev/media
curl -fsSL "$cdn/startup-poster-$version.webp" | cmp - ../../site/media/startup-poster.webp
verify_video() {
  curl -fsSL "$cdn/$2" | cmp - "$1"
  size=$(wc -c < "$1")
  echo "Expected Content-Length $size"
  curl -fsSI "$cdn/$2"
  curl -sS -o /dev/null -w 'range=%{http_code}\n' -r 0-1023 "$cdn/$2"
  curl -sS -o /dev/null -w 'out-of-range=%{http_code}\n' -r "$size-" "$cdn/$2"
}
verify_video ../../site/media/startup.mp4 "startup-$version-en.mp4"
verify_video ../../site/media/startup-zh.mp4 "startup-$version-zh.mp4"
```

Update each project page to use the verified URL for its language.

## Creating the namespace from scratch

If the KV namespace is ever recreated, create it and update the `id` in
`wrangler.toml`:

```sh
cd contrib/cloudflare-media
npx wrangler@4.147.0 kv namespace create forge-bot-media
```

The Worker name is part of the public URL, so keep it `forge-bot-cdn` unless the
URL embedded in `site/index.html` and `site/zh.html` is updated at the same time.
