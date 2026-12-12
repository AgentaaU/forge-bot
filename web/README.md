# Web pages

This directory contains the HTML templates, shared light and dark styles in
`dashboard.css`, admin script, notification JavaScript and service worker,
web app manifest and PNG icons. Rust embeds them with `include_str!` and
`include_bytes!`. Deployments need only the forge-bot binary. Rebuild it
after changing any of these files.

HTML templates passed to Rust's `format!` use `{name}` (or `{}`) placeholders.
Literal CSS/JavaScript braces in those templates must be doubled (`{{` / `}}`).
The standalone JavaScript and manifest files use ordinary braces. Rust keeps
routing, data preparation, and escaping of dynamic values.

Run `cargo test --all --locked` for rendering and route coverage and
`node contrib/validate-notify-page.mjs` for notification browser regressions.
With Playwright, Chromium and Firefox installed, run `node --test tests/*.cjs`
for narrow layouts, scroll restoration on refresh and admin interactions.
