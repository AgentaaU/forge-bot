# Project page

This directory contains the standalone project landing page, separate from the
Rust-embedded operational pages in `web/`. It uses plain HTML and CSS, system
fonts, and no JavaScript, package installation, or build step. Asset URLs are
relative so the same page works at `/` or a GitHub Pages project subpath.

Preview from the repository root:

```sh
python3 -m http.server 8000 --directory site
# Open http://localhost:8000
```

## Languages

`index.html` is the English page and `zh.html` is the Simplified Chinese page.
Each navigation bar links to the other language without requiring JavaScript.
Both pages share `style.css` and use relative language links so switching also
works under a GitHub Pages project subpath. Keep both pages in sync when
changing content, including titles, descriptions, and accessibility labels.
The documentation links currently point to the existing English documentation.

## Publishing on GitHub Pages

The GitHub mirror referenced by the project docs is `AgentaaU/forge-bot`.
A repository administrator must enable **Settings → Pages → Build and
deployment → Source → GitHub Actions** on that mirror and allow the
`github-pages` environment to deploy from `main`.

After these files reach the mirror's `main`, `.github/workflows/pages.yml`
uploads `site/` and deploys it with GitHub's Pages actions. It can also be run
manually from the Actions tab. The deployment reports the published URL;
without a custom domain, it is expected at
`https://agentaau.github.io/forge-bot/`. This address is not a claim that the
site has already been published.

The deployment job is skipped on Forgejo because GitHub Pages needs GitHub's
API and OIDC provider. No GitHub token is stored in this repository. Static
files can also be served by any ordinary web server.

When updating the page, keep its feature descriptions aligned with `README.md`
and check mobile layouts, keyboard navigation, and the documentation links.
GitHub workflow setup reference:
https://docs.github.com/en/pages/getting-started-with-github-pages/using-custom-workflows-with-github-pages

## Startup video

The tour lasts 2 minutes and 20 seconds. It follows a shipping bug from an issue comment to
a linked pull request and a second review. It covers agent selection, live
follow-ups, scheduling, quota fallback and opt-in Forgejo automation. The
second half shows the web dashboard, roles, notifications, Emacs and setup.

The [English](https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v6-en.mp4)
and [Mandarin](https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v6-zh.mp4)
editions use AI-generated narration, the original score and the same English
visuals. Both players offer English and Simplified Chinese text tracks.
The Chinese page enables Chinese captions by default. The timed scene guides
describe additional details visible on screen.

The players use native controls, inline playback, a shared local poster and
`preload="none"`. The Cloudflare Worker serves the MP4s from KV with byte
ranges for seeking. The [media guide](../contrib/cloudflare-media/README.md)
lists the archived files and checksums.

Keep generated media out of Git. The Pages workflow downloads each page's
first source as its local fallback (`media/startup.mp4` for English and
`media/startup-zh.mp4` for Mandarin). Either download failing stops deployment.
For local playback tests, run the workflow's download step and use a server
with byte-range support.

### Regenerating the walkthrough

The renderer uses Python 3 with Pycairo, NumPy and Pillow, ffmpeg with
libx264 and AAC, Chromium, Fira Sans and JetBrains Mono. Set `CHROMIUM` to
an executable path to override browser discovery. The renderer also looks
for Chromium in the Playwright cache. Run from the repository root.

```sh
python3 contrib/render-startup-video.py
ffprobe -v error -show_entries stream=codec_name,width,height,pix_fmt,avg_frame_rate:format=duration,size site/media/startup.mp4
ffmpeg -v error -xerror -i site/media/startup.mp4 -f null -
```

`contrib/walkthrough/` draws the animation and synthesizes the music. It
renders the Status, session details, Statistics and Admin templates from
`web/` in a temporary Chromium profile with fictional data. No running bot
or credentials are needed. Check the close-ups if the dashboard layout or
system fonts change.

The renderer writes `site/media/startup-poster.webp` and an **instrumental**
`site/media/startup.mp4`. The v6 release uses the [published v5 MP4](https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v5.mp4) as its
instrumental master to preserve all 4,200 frames. For a new cut, use the
rendered master. Move it aside before creating the English fallback.

### Mixing narration

The two voice-only tracks are mono 24 kHz FLACs in the private R2 archive.
Each has 18 passages aligned to the walkthrough, including the opening and
closing scenes. The v6 voices are `en-US-AndrewNeural` and
`zh-CN-YunxiNeural`. The scripts are in `site/media/startup-{en,zh}.vtt`.
When changing the timing, align the voice tracks and both WebVTT files with
the new scenes. Supply voice tracks that span the full video, including
pauses. The following mix lowers the original score by 14 dB and copies the
video stream without re-encoding it.

From the repository root, with the R2 remote and bucket from the media guide
and the instrumental master in place, run

```sh
set -eu
work=$(mktemp -d)
mv site/media/startup.mp4 "$work/master.mp4"
for lang in en zh; do
  voice="startup-v6-$lang-voice.flac"
  rclone copyto "r2:${R2_BUCKET}/forge-bot/media/$voice" "$work/$voice"
  case "$lang" in
    en) tag=eng; out=site/media/startup.mp4; title='English tour' ;;
    zh) tag=zho; out=site/media/startup-zh.mp4; title='普通话介绍' ;;
  esac
  ffmpeg -i "$work/master.mp4" -i "$work/$voice" \
    -filter_complex '[0:a]volume=-14dB[m];[1:a]pan=stereo|c0=c0|c1=c0[v];[m][v]amix=inputs=2:duration=shortest:normalize=0,alimiter=limit=0.8:level=false:latency=true[a]' \
    -map 0:v -map '[a]' -c:v copy -c:a aac -b:a 160k \
    -metadata:s:a:0 "language=$tag" -metadata "title=forge-bot | $title" \
    -metadata 'comment=AI-generated narration, original instrumental score' \
    -movflags +faststart -y "$out"
  ffprobe -v error -show_entries stream=codec_name,duration,nb_frames:format=size "$out"
  ffmpeg -v error -xerror -i "$out" -f null -
done
```

Check that both streams run for 140 seconds in each v6 MP4. Each file must
fit in a single Workers KV value (25 MiB).

### Publishing a replacement

1. Review both cuts, the poster, scene guides and text tracks.
2. Follow the [media guide](../contrib/cloudflare-media/README.md) to archive
   and verify the files. Use fresh keys because the Worker serves immutable URLs.
3. Update the primary source and both download links on each page to its own
   language edition. Keep the local fallback paths unchanged.
4. Test playback, seeking and captions on both pages, then block the CDN and
   repeat. Keep the previous version available through deployment.
