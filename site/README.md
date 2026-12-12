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

The 32-second silent walkthrough follows a checkout bug in an example shop.
You mention an agent on issue #42. The gateway checks the request and the
agent fixes the free-shipping threshold. A follow-up on linked PR #43 prompts
the agent to add a regression test. Both pages use the same English video
and provide transcripts in their respective languages.

The player uses native controls, inline playback and `preload="none"`. It shows
the committed poster until playback. The primary MP4 streams from the
[Cloudflare Worker](https://forge-bot-cdn.forge-bot-media.workers.dev/media/startup-v3.mp4)
with HTTP byte ranges for seeking. The Worker reads from Workers KV. A private
Cloudflare R2 bucket holds the same MP4 and poster for recovery.

The generated MP4 stays out of Git. The Pages workflow reads the first source
from `index.html` and downloads it to `site/media/startup.mp4` for the local
fallback. A failed download stops deployment. For local fallback tests, render
the file first and use a server that supports byte ranges for seeking.

### Regenerating the walkthrough

Install Python with Pillow, ffmpeg with libx264, and the Regular and Bold TTF
files for Fira Sans and JetBrains Mono. Set `FONTS` in the renderer if the
fonts are outside `/usr/share/fonts/TTF`. Run from the repository root.

```sh
python3 contrib/render-startup-video.py
ffprobe -v error -show_entries stream=codec_name,width,height,pix_fmt,avg_frame_rate:format=duration,size site/media/startup.mp4
ffmpeg -v error -xerror -i site/media/startup.mp4 -f null -
```

The renderer writes `site/media/startup-poster.webp` and a seven-scene,
1920×1080 H.264 video at 30 fps with yuv420p and MP4 fast start. All graphics
are drawn locally.

### Publishing a replacement

1. Review the render, update both transcripts and commit the new poster.
2. Follow the [media guide](../contrib/cloudflare-media/README.md) to store
   and verify both files in R2 and KV. Use fresh keys for each release because
   the Worker serves immutable URLs.
3. Update the primary video source and both download links in `index.html`
   and `zh.html`. Keep the local fallback path unchanged.
4. Test playback and seeking on both pages, then block the CDN to check the
   local fallback. Keep the previous version available through deployment.
