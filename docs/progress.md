# Progress and results as JSON lines (`--progress`)

For another program (the Mac app, ItsWiz, scripts) that runs `pdfable` and follows along. This is the contract: fields are
only added, so ignore unknown events and fields.

```
pdfable --progress - in.pdf out.pdf        # JSON on stdout (the human lines on stdout are left out)
pdfable --progress run.jsonl in.pdf        # JSON to a file, stdout as usual
```

One input file per run, one JSON object per line, flushed as it happens. Without the flag, output and stderr are unchanged.
stderr stays free text with or without it. The progress file is overwritten; a name ending in `.pdf` is refused. It only
works when converting (not with `--page-count`, `--classify` or `--text`).

| event | fields | when |
| --- | --- | --- |
| `start` | `file`, `pages` (input pages) | the input was read |
| `page` | `page` (input page, from 1) | that page is converted. One per input page, in the order they finish, not page order. A split spread is still one |
| `warning` | `reason` (`unsplit_double_page`), `pages` | pages that need a manual look (exit code 2) |
| `result` | `status` (`written` or `not_smaller`), `output` (path, or `null`), `input_bytes`, `output_bytes` | last line of a successful run |
| `error` | `file` (or `null`), `message` | the run failed (exit code not 0 or 2) |

The first `page` line can take a while: crop, split and rotate measure every page first.

A wrong option that comes before `--progress` on the command line is only reported on stderr, so also check the exit code.

## Examples

Written:

```json
{"event":"start","file":"in.pdf","pages":2}
{"event":"page","page":2}
{"event":"page","page":1}
{"event":"result","status":"written","output":"out.pdf","input_bytes":183220,"output_bytes":41872}
```

Not smaller (exit code 0, no file written):

```json
{"event":"start","file":"small.pdf","pages":1}
{"event":"page","page":1}
{"event":"result","status":"not_smaller","output":null,"input_bytes":900,"output_bytes":2400}
```

Pages to check (written, exit code 2):

```json
{"event":"start","file":"spreads.pdf","pages":1}
{"event":"page","page":1}
{"event":"warning","reason":"unsplit_double_page","pages":[1]}
{"event":"result","status":"written","output":"out.pdf","input_bytes":183220,"output_bytes":41872}
```
