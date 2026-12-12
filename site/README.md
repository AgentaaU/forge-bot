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

The tour uses English on-screen text and an original instrumental score.
Both pages have timestamped transcripts and a selectable Simplified Chinese
subtitle track (`media/startup-zh.vtt`), enabled by default on `zh.html`.
Keep the timestamps and cues aligned with the scene lengths in the renderer.

The player uses native controls, inline playback and `preload="none"`. It shows
the committed poster until playback. The primary MP4 streams from the
[Cloudflare Worker](https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v5.mp4)
with HTTP byte ranges for seeking. The Worker reads from Workers KV. A private
Cloudflare R2 bucket holds the same MP4 and poster for recovery.

The generated MP4 stays out of Git. The Pages workflow reads the first source
from `index.html` and downloads it to `site/media/startup.mp4` for the local
fallback. A failed download stops deployment. For local fallback tests, render
the file first and use a server that supports byte ranges for seeking.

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

The outputs are `site/media/startup-poster.webp` and `site/media/startup.mp4`
(1920×1080, 30 fps, H.264 yuv420p, stereo AAC, MP4 fast start). The current
cut has 4,200 frames. The video must fit in a single Workers KV value.

### Publishing a replacement

1. Review the render. Update the poster, both transcripts and the subtitle track.
2. Follow the [media guide](../contrib/cloudflare-media/README.md) to store
   and verify both files in R2 and KV. Use fresh keys for each release because
   the Worker serves immutable URLs.
3. Update the primary video source and both download links in `index.html`
   and `zh.html`. Keep the local fallback path unchanged.
4. Test playback and seeking on both pages, then block the CDN to check the
   local fallback. Keep the previous version available through deployment.
