# Pitlane website

`index.html` is the whole site: one self-contained, offline page (fonts, styles and scripts embedded, no network
requests). Open it in a browser.

Sources are in `src/studio/` (`index.html`, `style.css`, `scroll.css`, `app.js`) and the favicon in
`src/core/favicon.svg`. Rebuild with:

```sh
python3 site/build.py [--site-url https://example.org]
```

The builder checks for unresolved markers, external URLs and dependencies, and a one-MB budget. The demonstrations on
the page are local simulations with made-up projects; nothing is created or sent anywhere.
