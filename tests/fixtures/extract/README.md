# Extractor fixtures

Real files from real tools, so the extractors meet the OOXML that Word, PowerPoint and Excel emit, not hand-written XML that only covers what the parser already does. `sample.html` is hand-written, since the point is the boilerplate a page carries.

Each file holds a `<type>zebrasearch` token, so an ingest test can prove the note reached the index.

| File | Built with |
|---|---|
| `sample.docx` | `pandoc docx.md -o sample.docx` |
| `sample.pptx` | `pandoc pptx.md -o sample.pptx`, with a `::: notes` block for the speaker notes |
| `sample.xlsx` | `openpyxl`, two sheets, one with a number column |
| `sample.html` | By hand: a `<title>`, `script`, `style`, `nav` and `footer` around the article |
