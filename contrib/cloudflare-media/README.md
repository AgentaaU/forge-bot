# Cloudflare media CDN

The project pages stream the startup video from a small Cloudflare Worker
(`forge-bot-cdn`) that reads the asset from Workers KV and serves it with HTTP
byte-range support. This directory is the deployable source for that Worker.

- Worker URL — `https://forge-bot-cdn.forge-bot-media.workers.dev`
- Video — `https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v5.mp4`
- Poster — `https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-poster-v5.webp`
- KV namespace — `forge-bot-media` (`418b77163d444d4db0fb1a25b45521d8`)
- KV keys — `media/startup-v5.mp4`, `media/startup-poster-v5.webp`

The published MP4 is 17,079,368 bytes. Its SHA-256 digest is
`f9d518ed98e788c8d84380256eebbe74dc621aa8c5d6950b9dcc326def6201a1`.

The private Cloudflare R2 archive holds the same files under `forge-bot/media/`.
Pages serves a local copy of the poster. The deployment workflow downloads
the MP4 from the Worker for fallback playback. Keep the generated MP4 out of Git.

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

Render the files using the [site guide](../../site/README.md#regenerating-the-walkthrough).
The Worker marks assets immutable for one year. Pick a fresh version for
both files before uploading. The following example uses `v6` after `v5`.

First archive the files with an R2-scoped rclone remote named `r2` and set
`R2_BUCKET` to the private bucket name. Verify each object by downloading it.

```sh
set -eu
version=v6
archive="r2:${R2_BUCKET}/forge-bot/media"
video="startup-$version.mp4"
poster="startup-poster-$version.webp"
rclone copyto --immutable ../../site/media/startup.mp4 "$archive/$video"
rclone copyto --immutable ../../site/media/startup-poster.webp "$archive/$poster"
rclone cat "$archive/$video" | cmp - ../../site/media/startup.mp4
rclone cat "$archive/$poster" | cmp - ../../site/media/startup-poster.webp
```

In the same shell, upload the identical files to production KV. The
`--remote` flag selects production. The Worker already serves versioned
`media/*.mp4` and `media/*.webp` keys, so a media update needs no redeploy.

```sh
npx wrangler@4.147.0 kv key put "media/$video" \
  --path ../../site/media/startup.mp4 \
  --namespace-id 418b77163d444d4db0fb1a25b45521d8 --remote
npx wrangler@4.147.0 kv key put "media/$poster" \
  --path ../../site/media/startup-poster.webp \
  --namespace-id 418b77163d444d4db0fb1a25b45521d8 --remote
```

## Verifying the upload

Allow about a minute for KV propagation if a new key returns `404`.
Compare both files against the local render and check the video headers.

```sh
cdn=https://forge-bot-cdn.forge-bot-media.workers.dev/media
curl -fsSL "$cdn/$video" | cmp - ../../site/media/startup.mp4
curl -fsSL "$cdn/$poster" | cmp - ../../site/media/startup-poster.webp
size=$(wc -c < ../../site/media/startup.mp4)
curl -fsSI "$cdn/$video"
curl -sS -o /dev/null -w 'range=%{http_code}\n' -r 0-1023 "$cdn/$video"
curl -sS -o /dev/null -w 'out-of-range=%{http_code}\n' -r "$size-" "$cdn/$video"
```

Expect `Content-Length` to equal `$size`, `206` for the first range, and
`416` for the second. Update both project pages to use the verified URL.

## Creating the namespace from scratch

If the KV namespace is ever recreated, create it and update the `id` in
`wrangler.toml`:

```sh
cd contrib/cloudflare-media
npx wrangler@4.147.0 kv namespace create forge-bot-media
```

The Worker name is part of the public URL, so keep it `forge-bot-cdn` unless the
URL embedded in `site/index.html` and `site/zh.html` is updated at the same time.
