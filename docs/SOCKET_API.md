# `skyd` Socket API (`hands/OPS.md`)

Unix domain socket: `/run/user/<uid>/skyd.sock` (newline-delimited JSON, one request -> one response).

## Top-Level Operations

### `ping`
```json
{"op":"ping"}
```
Response:
```json
{"ok":true,"fps":5.8,"session":"ready"}
```
`session` is `"starting" | "waiting_consent" | "ready" | "error"`.

### `frame`
```json
{"op":"frame","max_w":1280,"quality":70,"since":null}
```
- `max_w` (default `1280`): downscale width (`0` for native capture width).
- `quality` (default `70`): JPEG quality `1..100`.
- `since` (optional `u64`): if equal to latest `frame_id`, returns immediately with `changed: false` and no `jpeg_b64`.

Response:
```json
{"ok":true,"frame_id":42,"w":1280,"h":720,"scale":1.5,"changed":true,"age_ms":12,"jpeg_b64":"..."}
```

### `act`
```json
{"op":"act","actions":[...],"return_frame":true,"max_w":1280,"quality":70}
```
Executes `actions` sequentially under the input lock.
Response:
```json
{"ok":true,"done":2,"timings_ms":{"inject":85.4,"settle":0.0},"frame":{...}}
```
- If `return_frame` is `true` and the last action was not a wait/macro action, waits up to `120ms` for a frame change before capturing `frame`.

### `abort`
```json
{"op":"abort"}
```
Cancels any in-flight `act` batch and releases held buttons/keys.

---

## Actions (`"t"`)

Coordinates default to `"space":"screen"` (`1920x1080`). Pass `"space":"image"` to scale from the returned image dimensions (`w x h` at `max_w`) to screen pixels.

1. **`move`**: `{"t":"move","x":100,"y":200,"space":"screen"}`
2. **`click`**: `{"t":"click","x":100,"y":200,"button":"left","n":1,"space":"screen"}`
   - `button`: `"left" | "right" | "middle"` (default `"left"`).
   - `n`: click count (default `1`).
   - Automatically waits for focus-change settle (up to `100ms` for first frame change, then `35ms` quiet bounded by `180ms`) unless followed immediately by `wait_change` or `wait_stable`.
3. **`type`**: `{"t":"type","text":"hello"}`
   - Direct ASCII (`0x20..=0x7e`, `\n`, `\r`, `\t`, `\x08`, `\x1b`) is sent via X11 keysyms.
   - Non-ASCII runs are pasted via `wl-copy` + `Ctrl+V`; the previous Wayland clipboard content & MIME type is saved before typing and restored afterward.
4. **`key`**: `{"t":"key","keys":"ctrl+l"}`
   - Supports modifiers (`ctrl`, `alt`, `shift`, `super`/`meta`/`win`) joined with `+`, and named keys (`Return`/`Enter`, `Tab`, `Escape`/`Esc`, `BackSpace`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `Left`, `Up`, `Right`, `Down`, `F1`..`F12`, etc.).
   - Focus-changing keys (combos with `ctrl`/`alt`/`super`/`meta`, or `Tab`/`Return`/`Escape`/`F1..F12`) automatically wait for focus-change settle unless followed immediately by `wait_change` or `wait_stable`.
5. **`scroll`**: `{"t":"scroll","x":600,"y":400,"dy":3,"dx":0,"space":"screen"}`
   - Moves pointer to `(x, y)` and emits discrete wheel detents via `NotifyPointerAxisDiscrete`.
   - In Chrome on GNOME Wayland: `1` unit of `dy` = `120px` (positive `dy` scrolls down, negative `dy` scrolls up).
6. **`drag`**: `{"t":"drag","x1":100,"y1":100,"x2":300,"y2":300,"button":"left","space":"screen"}`
7. **`wait_change`**: `{"t":"wait_change","timeout_ms":800}`
   - Returns as soon as `frame_id` advances, or after `timeout_ms` (default `800`).
8. **`wait_stable`** *(new)*: `{"t":"wait_stable","quiet_ms":300,"timeout_ms":8000}`
   - Waits until the screen stops changing for `quiet_ms` (default `300`), bounded by `timeout_ms` (default `8000`).
   - Uses an area diff threshold (`12` of `160x90` = `14,400` grid cells, ~`0.08%` of screen area) so tiny blinking carets and small tab spinners do not reset the quiet timer.
9. **`open_url`** *(new)*: `{"t":"open_url","url":"http://127.0.0.1:8777/","quiet_ms":300,"timeout_ms":8000}`
   - Macro that executes: `ctrl+l` -> focus-settle -> `type(url)` -> `Return` -> `wait_stable(quiet_ms, timeout_ms)`.
