# brain site

The public site and documentation of brain, built with [Zola](https://www.getzola.org). The landing page is `templates/index.html`. The docs are markdown pages in `content/docs/`.

Built with Zola 0.23.6. Run these from this folder:

```sh
zola build                                    # writes the site to public/
zola serve --port 1111                        # serves it at http://127.0.0.1:1111 and rebuilds on change
zola check --skip-external-links              # checks every internal link and anchor
```

The `site` workflow builds and deploys it to GitHub Pages on a push to main that changes this folder. It then purges the site's pages from the Cloudflare cache, which needs the `CF_API_TOKEN` secret.

`zola serve` writes to `public/` too, so a `zola build` beside it overwrites what it serves. Stop one before you run the other.

## Layout

| Path | What it holds |
|---|---|
| `config.toml` | The base URL, the search index settings, and the author, repository and contact address in `[extra]` |
| `content/_index.md` | The landing page, rendered by `templates/index.html` |
| `content/docs/` | One markdown file per docs page, ordered by `weight` |
| `templates/base.html` | The header, the footer and the stylesheet links every page shares |
| `templates/docs-page.html`, `templates/docs-section.html` | The docs pages and the docs overview, both through `templates/partials/docs-layout.html` |
| `static/css/` | `base.css` (colors, type, header), `landing.css` and `docs.css`. Plain CSS, no Sass |
| `static/js/search.js` | The docs search, which reads `search_index.en.json` from this site |
| `static/llms.txt` | The list of docs pages for agents, served at `/llms.txt`. Add a line when you add a page |

## Rules

- Every internal link and asset goes through `get_url` or an `@/` link, so only `base_url` changes when the site moves. `zola build --base-url <url>` builds it for another address.
- The site makes no request to another host: no web fonts, no scripts and no analytics from elsewhere.
- Light and dark follow `prefers-color-scheme`. The animation stops under `prefers-reduced-motion`.
- Each statement in the docs is checked against the code or `brain --help`. A change to a flag, a route, a tool or a config key updates its page here.
- The site shows brain's own numbers and compares brain with no other tool.
