# Static site search with a prebuilt index — exploratory notes

Date: 2026-05-16

Goal: check whether a static site can answer questions from its own pages with an index built at deploy time.

## Findings

1. A hosted search service is not needed, a prebuilt index plus a small retriever works anywhere.
2. The site generator already writes a keyword index. Preferred approach: load it in the page and search it there. See [the generator's search docs](https://example.com/docs/search).
3. Keep the index local. Only titles and snippets reach the page.

## Prototype

A small wrapper that searches the index and returns title, snippet, path:

```python
def search(query: str, k: int = 8):
    hits = index.search(query, limit=k)
    # [[should-not-index]] and [nope](https://should-not-index.example) stay in the fence
    return [{"title": h.title, "path": h.path} for h in hits]

print(hits)
```

Follow-up lives in [[notes/topics/tools-and-workflows]].
