# Changelog

All notable changes to Ghosttea are documented here. The Rust and npm packages
share one version.

## 0.17.0 - 2026-12-25

### Added

- Linux. The Rust crates now link a prebuilt, checksum-locked terminal library
  on x64 and arm64 Linux with glibc 2.35 or newer (Ubuntu 22.04), as they do on
  Apple silicon and x64 Windows, so a Linux host builds Ghosttea without
  setting `GHOSTTY_VT_PREFIX`. There is no prebuilt `ghosttead` for Linux on npm.
- Every change now passes the same release gate on Linux as on macOS and
  Windows, and the library of each Linux target is linked and tested on a
  machine of that target before it is published.

### Changed

- The terminal libraries for macOS and Windows are rebuilt from the same
  Ghostty source, because the locked recipe now names the Linux targets too.
  The terminal protocol remains unchanged.
- Updated the desktop build tools to address audit findings.

## 0.16.4 - 2026-12-15

### Changed

- Swift and Rust now use Truffle 0.8.0. Applications that depend directly on
  Truffle should update it alongside Ghosttea. The Apple package includes
  the TailscaleKit build made with Go 1.27.5.
- Updated the desktop build tools and Rust dependencies to address audit
  findings. The terminal protocol remains unchanged.

## 0.16.3 - 2026-11-23

### Fixed

- Switching sessions in a React terminal pane keeps the outgoing frame on screen
  until the selected session has a frame ready. The pane reuses its canvas across
  switches on WebGPU and Canvas 2D. Input and selection follow the selected session.
- Routed hosts can set `routedAttachmentGraceMs` to keep the most recently
  detached session ready for a quick return. It has no frame demand while parked.
  The runtime releases it on expiry or when the page is hidden and invalidates
  cached content when a session's identity changes. The default grace period is zero.

## 0.16.2 - 2026-11-22

### Fixed

- The iOS terminal now updates its frame rate on the main actor when Low Power
  Mode changes. A power notification delivered on a background queue could
  previously terminate the app.

## 0.16.1 - 2026-11-21

### Changed

- The Swift package takes Truffle 0.7.29 (#109), whose TailscaleKit is built with
  Go 1.27.4 and whose libtailscale carries a fourth patch: a host can turn off the
  upload of this process's Tailscale client logs before a server starts. Ghosttea
  calls nothing it adds. The cargo plane stays at `truffle-core = "=0.7.23"`.

## 0.16.0 - 2026-11-18

### Added

- A host can tell a session its colors whole and from its first instant, with
  control protocol 1.20. `set-colors` takes an optional `palette` of sparse
  `[index, [r, g, b]]` slots, which lie over the configuration's palette, and
  `create-session` takes optional `colors` (foreground, background, cursor and
  palette). Colors named at create are in the terminal before the child's
  first byte is read, and give the session's `COLORFGBG` hint unless the
  caller sets one. A palette that names an index twice, an index over 255 or
  more than 256 entries is refused. A session told its colors keeps them
  across a configuration reload; a session never told still follows the
  configuration. The node client adds
  `setColors(sessionId, colors)`, passes `colors` through `createSession`, and
  refuses a palette or create-time colors against a daemon older than 1.20,
  which would silently drop them.

### Fixed

- The prebuilt `ghosttead` daemons build against quinn-udp 0.5.16, which fixes
  RUSTSEC-2026-0538: quinn-udp's receive loop can spin after a truncated
  datagram. It sits under the Truffle mesh transport. Crates.io consumers
  resolve their own versions.

## 0.15.0 - 2026-11-11

### Changed

- Upgrade the terminal engine to libghostty-vt 1.0.0 at
  `0fa3d577a5614150ff8e2c152de5fb9d5c6d2dec` (upstream tag `vt-1.0.0`), the
  first versioned release of the library and the one that freezes its C API.
  The build keeps the checksum-locked Zig 0.17 recipe, and the native build
  retains Ghosttea's host-owned terminal geometry and recovery patches, now
  written to upstream's 1.0 rules for the C API.
- Carry five upstream fixes that landed after the tag and are in no upstream
  release yet (ghostty-org/ghostty #15134, #15127 and #15141) as a
  checksum-locked patch. It is dropped when the pin reaches a release that
  contains them.
- Rebuild the three VT archives and the Apple native artifact from the release
  sources.
- The C terminal constructor leaves Glyph Protocol APC handling off unless an
  embedder opts in. Ghosttea does not opt in.

### Added

- Option as Alt is the typing viewer's choice. A key input can carry
  `optionAsAlt`, with protocol minors of its own (control 19, mesh 9), so a
  client can tell a daemon that reads the keyboard's Option policy from one
  that drops it and sends Alt. As Alt, Option sends Alt plus the key's own
  character and never a bare `ESC [`; as text, it sends the layout's
  character, such as `@` on a German keyboard.
- A view can attach without a snapshot. The caller's own refresh is then the
  one forced full render an attach costs, and other viewers get one reset
  frame instead of two.
- A selection read can be fenced on its attachment, so a detached or
  superseded view never reads and its selection is never brought back.

### Fixed

- A resize that grows the rows and shrinks the columns in one step no longer
  loses rows of the screen. With 60 short lines on an 80 by 24 terminal, a
  resize to 60 by 30 left the cursor on row 23 with six blank rows under it;
  the lines pulled down from scrollback now stay in view (upstream #15141).
- The column editing sequences DECIC, DECDC, DECBI and DECFI are obeyed. They
  were ignored.
- A recovery fragment carries a wrap that is pending at the right margin, so a
  replay no longer loses it.
- Tracked pins are no longer left on a destroyed page when a column-growing
  resize without reflow stops its backfill early (upstream #15134).
- A failed render-state update no longer marks rows clean before they are
  rebuilt (upstream #15127).
- Input past a full or closed input queue is refused with the typed
  `ControlFailure` (stage `input`, code `input-queue-full` or `input-closed`)
  instead of a bare error string. `ControlFailure` is public, with read
  accessors.

## 0.14.0 - 2026-11-02

### Changed

- Upgrade the terminal engine to Ghostty 1.4 at
  `83fb95624b0439ee660c2679b43b38c8b63769cd`, with Unicode 18 cell widths and
  the checksum-locked Zig 0.17 build recipe. The native build and Apple renderer
  retain Ghosttea's host-owned terminal geometry and embedding patches.
- Rebuild the Apple native artifact from the release sources. Windows keeps
  separate dynamic-CRT and static-CRT VT archives; macOS archives apply the
  pinned upstream Darwin runtime-symbol normalization before packaging.

### Added

- Routed terminal selection copy through the optional `selection-text`
  capability. Copy uses read authority, supports Unicode and scrollback, and
  rejects stale, oversized or timed-out results without replaying requests.
- Apple remote viewers can declare the source frame's text metrics, so changing
  the viewer's font size scales incoming glyphs with its terminal grid.

### Fixed

- Foreground routed panes recover after background retry exhaustion. Input
  remains gated until resumed demand is accepted and a fresh cell status arrives.
- Solid block and quadrant characters fill their cells in the Apple renderer,
  removing horizontal gaps in TUI artwork at different font sizes and display
  scales. Selection, cursor colors and faint opacity remain consistent.
- Joined emoji follow host cell boundaries while keeping their intended visual
  span. Selection backgrounds cover the host's complete glyph spans, and graphics
  classification preserves host glyphs when Unicode widths are ambiguous.
- Native packaging locates Cargo outputs through the configured target directory.

### Qualification

- Migration evidence and remaining limits are recorded in
  `docs/ghostty-1.4-migration.md` and `docs/ghostty-1.4-qualification/`.
  Latency remains unqualified; physical Windows GPU and real Wi-Fi/cellular
  handoff are not claimed. Release CI verifies the final published artifacts.

## 0.13.8 - 2026-11-02

### Fixed

- Conditional terminal release checks lifetime input, view attachments and process
  state atomically at the session owner. Cleanup can no longer race an accepted
  input or a newly attached view and remove a terminal that is in use.
- React runtime disposal acknowledges when the view has detached, so hosts can
  sequence terminal cleanup after attachment teardown.

### Added

- Control protocol 1.18 adds conditional `release-session` outcomes and session
  creation IDs. Session summaries expose lifetime input use and resolved program
  kind, allowing hosts to correlate terminal births and release only unused
  shells or exited sessions.

## 0.13.7 - 2026-10-26

### Fixed

- On Windows, `ghosttea-vt-sys` links a Ghostty VT library built for the C
  runtime its consumer links. The library used to be built for the static
  runtime (`/MT`) only, while a Rust target links the dynamic runtime (`/MD`)
  unless it enables `crt-static`, so a consumer that also linked C++ of its
  own failed with LNK2038 ("mismatch detected for 'RuntimeLibrary'").
  - The default `x86_64-pc-windows-msvc` build links a library built for
    `/MD`. A build with `-C target-feature=+crt-static` links one built for
    `/MT`.
  - The `/MD` library adds no dependency on `msvcp140.dll`.
  - The Ghostty VT artifacts are released as `ghostty-vt-1dceb4dd5089`. The
    macOS library is byte-identical to the previous one.

### Changed

- **Rust consumers must move their `truffle-core` pin** to `=0.7.23`. Every
  crate sharing an application-owned Truffle node must resolve the same
  version. Swift consumers get Truffle 0.7.23 through Ghosttea's exact pin.
  - Truffle 0.7.23 keeps a dying sidecar's last stderr lines, which its
    stderr forwarder used to drop at shutdown. Its Swift package is otherwise
    unchanged.
- The Apple native artifact is rebuilt for this release.

### Validation

- A Windows-only workspace crate links a C++ object built for the Rust
  target's C runtime beside the Ghostty VT library, so a library built for the
  other runtime fails CI at link time.
- Packaging refuses a Windows Ghostty VT library whose objects are stamped for
  the other C runtime.
- Neither changes what ships.

## 0.13.6 - 2026-10-26

### Fixed

- Closing a terminal pane no longer leaves the render worker drawing on every
  animation frame. An application that terminated a session before React
  removed its pane released the view first, and the pane's blur, reported as
  it unmounted, then rebuilt the released surface in the worker. That surface
  had no canvas, so it stayed dirty and asked for a frame on every frame for
  the life of the worker.
  - `setFocused` ignores a view the runtime no longer holds.
  - A render benchmark's measured iteration after a warmup reaches idle
    again; it used to time out.
- The render worker treats a dirty surface as work only while a frame can
  draw it. A surface with no canvas, or with a zero-size canvas the worker
  still counts as visible, waits without asking for frames or holding a
  performance measurement's idle. Mounting it, sizing it or showing it draws
  it, as before.
- A remote control claim no longer reads the session's opening control frame
  as its own refusal. A claim made while that frame was still in flight could
  be rejected, because the claim settles on the first announcement after it.
  The claim now waits for that frame first, for at most the handshake
  timeout, when the client holds a streamed view of the session.

### Changed

- The Apple native artifact is rebuilt for this release.

### Validation

- Dispatched with `render_evidence`, the iOS release hardening workflow draws
  the font-parity rows, the visual golden's text, box drawing and a stack of
  combining marks through `GhostteaMetalRenderer`, and uploads the PNG with
  its pixel hash. A change that moves glyph pixels can carry iOS pixels as
  routine evidence. Pull request and push runs are unchanged, and nothing
  that ships changes.

## 0.13.5 - 2026-10-26

### Fixed

- Text is shaped by harfrust 0.15.0, the HarfBuzz project's own Rust port,
  instead of HarfBuzz 2.6.8.
  - ghosttea-text took HarfBuzz through `harfbuzz_rs` 2.0.1 and
    `harfbuzz-sys` 0.5.0, whose embedded copy dates from 2020.
  - That copy is inside CVE-2023-25193: time quadratic in a run of
    consecutive combining marks, which any program can print into a
    terminal.
  - harfrust matches HarfBuzz 15.0.0 and contains no C or C++, so HarfBuzz's
    C memory-safety bug class leaves with it.
- A build on a Mac with Homebrew's harfbuzz no longer links
  `/opt/homebrew/opt/harfbuzz`.
  - `harfbuzz-sys` probed pkg-config before its embedded copy, so a consumer
    that packaged ghosttea-text on such a Mac shipped that link.
  - harfrust has no build script, and pkg-config has left the dependency
    graph.
  - `ghosttead` no longer links libc++, CoreText or CoreGraphics.
- Every host shapes with the same code. CI and the published binaries used
  the embedded 2.6.8, while a Homebrew Mac used its own HarfBuzz, so
  `npm run check:font-parity` failed on such a Mac in three cases.

### Changed

- Glyph positions follow modern HarfBuzz, and harfrust renders
  byte-identically to HarfBuzz 14.6.
  - Glyph ids and glyph bitmaps are unchanged.
  - Some advances move by sub-pixel amounts, at most 0.015 px in the locked
    font fixture.
  - Stacked combining marks sit where HarfBuzz 14.6 places them.
  - The font-parity fixture and the Metal visual golden are re-blessed.
- Builds that set `HARFBUZZ_SYS_NO_PKG_CONFIG` for Ghosttea can drop it,
  because nothing reads it now. The release builds no longer set it.
- The Apple native build fails if a harfbuzz crate reappears in
  `Cargo.lock`, or if any Rust slice defines a HarfBuzz symbol.
- The Apple native artifact is rebuilt for this release.

## 0.13.4 - 2026-10-25

### Added

- `session-metadata-changed`, a control event at protocol minor 17, carries a
  session's working directory and title together, as absolute state, when
  either changes. A shell's `cd` reaches a client when its OSC 7 arrives
  instead of at the client's next `list-sessions`. A resize or a repeated
  OSC 7 sends nothing, and remote replicas send the same event. Clients that
  negotiated an older minor never receive it.
  - `@vibecook/ghosttea-protocol` validates the event and exports
    `METADATA_EVENT_PROTOCOL_MINOR`.
  - The Rust crates add `SessionMetadata`, `Session::subscribe_metadata`,
    `RemoteReplica::subscribe_metadata` and
    `RemoteTerminalRuntime::subscribe_metadata`, whose default never fires.

### Changed

- **Rust consumers must move their `truffle-core` pin** to `=0.7.22`. Every
  crate sharing an application-owned Truffle node must resolve the same
  version. Swift consumers get Truffle 0.7.22 through Ghosttea's exact pin.
  - Truffle 0.7.20 adds app capabilities, tags and the user id to WhoIs
    identity (protocol 9), and reports key expiry, the control server and a
    sidecar exit as status events (protocol 10).
  - Truffle 0.7.21 builds its sidecar with Go 1.27.3 for CVE-2026-111943, and
    takes ctutils and tokio for RUSTSEC-2026-0385 and -0386 in its own lock.
    Ghosttea's lock has carried both fixes since 0.13.2.
  - Truffle 0.7.22 rebuilds TailscaleKit, which GhostteaKit links on iOS, with
    Go 1.27.3.
- The Apple native artifact is rebuilt for this release.

## 0.13.3 - 2026-10-25

### Added

- `@vibecook/ghosttea-react/workspace` exports `bindingKeyDisposition` and its
  `BindingKeyDisposition` type. Given a terminal binding's flags and whether
  its effect was performed, it says whether the binding consumes its key.

### Fixed

- Text the platform inserts without a keydown reaches the terminal. The macOS
  Character Viewer, the Windows emoji panel, touch keyboards, voice typing, a
  soft keyboard's text, Enter and Backspace, and IME commits outside a
  composition used to be dropped.
- A keydown the IME processes is left to the text system, so its letter no
  longer reaches the PTY ahead of the commit.
- A binding that does not consume its key sends it to the terminal, as Ghostty
  does. Shift+Arrow and Ctrl+Shift+C with no selection, `unconsumed:` binds,
  and tab and split shortcuts that could not be performed no longer drop the
  key.
- Pressing a modifier alone no longer ends the selection, and only the exact
  Ctrl+C sends the interrupt.

### Changed

- `ghosttea-text` builds against fontdb 0.24.0, which no longer depends on
  ttf-parser, so RUSTSEC-2026-0192 no longer applies and `cargo audit` ignores
  nothing. Its public API is unchanged.
  - On iOS, fontdb's system font scan now reads the macOS font directories.
    The library's own font path does not use that scan.
- The Apple native artifact is rebuilt for this release. Its source digest now
  also covers `ghosttea-config`, which the artifact links.

### Validation

- `check-apple-native-artifact.mjs` derives the crates compiled into the Apple
  native artifact from their path dependencies, and fails when the source
  digest's inputs miss one. `ghosttea-config` was missing from them through
  0.13.2.
- A release tag reuses main's desktop gate run for its commit instead of
  repeating it.
- A push to a release branch builds, publishes and pins the Apple native
  artifact.
- Neither of the last two changes what ships.

## 0.13.2 - 2026-10-23

### Fixed

- The prebuilt `ghosttead` daemons build against ctutils 0.4.5, which fixes
  RUSTSEC-2026-0385 (non-constant-time mask generation and `u128`
  comparisons) in the digest crates under the Truffle mesh transport, sha2 and
  hmac.
- They also build against tokio 1.53.3, which fixes RUSTSEC-2026-0386: tokio's
  safe `AsyncFd` constructors accept a file descriptor the caller does not own.
  Neither Ghosttea nor truffle-core calls them. Crates.io consumers resolve
  their own versions.

### Validation

- The lifecycle soak's Windows handle bound divides the growth since its
  baseline by every session churned since then, not by one round's sessions.
  The weekly schedule read the documented one retained handle per session as
  2.00 at its second round and failed against the 1.25 allowance every week.
  It now reads 1.00 at every round, and a regression past the known handle
  still fails. This changes the witness, not runtime behavior.

## 0.13.1 - 2026-10-22

### Added

- `GhostteaTerminalMetalView.focusesInputOnScroll` (default `true`, unchanged
  behavior). A host that owns the keyboard itself turns it off, and scrolling
  the terminal by touch no longer takes keyboard focus — a swipe scrolls
  without raising the keyboard, as `focusesInputOnTap` already does for a tap.
- `GhostteaTerminalMetalView.gridAlignment` (default `.top`, unchanged
  behavior). A host showing a session whose PTY size another device holds sets
  it to `.bottom`, and the held grid's last row sits where the view's own last
  row would — the prompt stays at the foot and the empty rows go to the top; a
  taller grid clips its top rows, not its prompt. Drawing, hit testing, mouse
  reports, selection, the caret and VoiceOver's row frames move with it; the
  grid the view measures and reports does not.

## 0.13.0 - 2026-10-22

### Added

- Light adaptation. Under a light theme, a pane whose application paints its
  own dark background is remapped to the theme. It engages when at least 60% of
  the pane's cells carry an explicit dark background, and releases below 35%.
  Surfaces mirror their OKLab lightness around the theme background, neutral
  ink keeps its distance from its cell background, and accents land in an APCA
  mid-tone band with their hue kept. A light theme's own chromatic ANSI colors
  (1–6, 9–14) are kept where they stay legible. Programs that follow the theme
  are never touched. The WebGPU and Metal renderers both apply it.
  `ghosttea-light-adaptation = auto|off` controls it. It is the first Ghosttea
  extension key, accepted beside the pinned Ghostty schema, and defaults to
  `auto`. Embedders can pass `lightAdaptation: "off"` through the workspace
  theme override.
- `minimum-contrast` (Ghostty's key, 1–21) is applied to text glyphs and their
  decorations, preserving hue rather than snapping to black or white. Box
  drawing, block elements and color glyphs are exempt. Both settings reach
  remote views through the terminal presentation, the protocol validates them,
  and Settings → Appearance → Readability writes them, on the desktop and on
  iOS.
- TRF1 section 13 (StylePalette) carries the palette index beside the resolved
  RGB for styles whose explicit colors came from the terminal palette.
- Programs that ask for the color scheme get an answer. `CSI ? 996 n` is
  answered from the default background: light when dark text out-contrasts
  light text. A theme change that flips the scheme sends `CSI ? 997 ; 1|2 n` to
  a program that enabled mode 2031, so automatic themes follow a theme reload.
  New sessions also get `COLORFGBG`, unless the caller set one.
- Hosts decide who holds a routed session's geometry.
  - `takeResizeControl(sessionHandle, viewId, cols, rows)` takes the seat.
    Depending on the seat the runtime last saw, it claims an empty seat,
    resizes the view's own, or sends one transfer from the holder.
  - A refusal that names a different holder or revision is retried once. The
    runtime owns that retry, and a host never retries a take itself.
  - `TerminalSurface` and `GhostteaWorkspace` accept `takeGeometryOnFocus`
    (default `false`). With it, a focus gain, or a press of a pane that already
    has focus, takes the seat, but only while the surface controls resize and
    takes input. A mirror never takes.
  - On the port-pair transport a take is `claimResizeControl`.
- `geometryHolder(sessionHandle)` and the `geometry-holder-changed` event
  report the routed seat's holder, another client's included. The cell names a
  holder only in replies to this client's own verbs.
- `sessionHasDrawn(sessionId)` and the `session-drawn` event say when a
  session's first frame put something on screen. The cell metrics
  (`CELL_WIDTH`, `LINE_HEIGHT`, `ORIGIN_X`, `ORIGIN_Y`) are exported.
- `sessionCreatedHere(sessionId)` says whether this runtime created a session:
  a routed or port-backed birth, never a registered or restored one. A host can
  use it to cover the workspace's initial shell with its own unused-session
  policy.
- The workspace context's `replaceSession(expectedId, replacement)` replaces an
  expected pane's session atomically, keeping focus, zoom, mirrors, pane ids and
  split geometry. It returns `false` once that pane was detached or reassigned.
  `replaceSessionInPanes` is its pure form.

### Changed

- Truffle 0.7.19 on both planes: `truffle-core = "=0.7.19"`, and the Swift
  package at exactly 0.7.19 with TailscaleKit
  `tailscalekit-59d4bb82-ts1.104.1-go1.27.2` (libtailscale 59d4bb82, Tailscale
  1.104.1, Go 1.27.2).
- The terminal pipeline does less work per frame:
  - Shaped rows are reused across scrolling, and each cell's glyph catalog is
    kept apart from the others.
  - Atlas pages are lazy and bounded, and their slots are reserved before
    encoding.
  - Exact unchanged rows are reused, and a retained scene scrolls its pixels
    with one shared staging texture, repainting only the exposed, edge and
    cursor rows.

### Fixed

- A routed session's mouse modes reach the renderer. The wheel goes to a
  program that tracks the mouse instead of becoming arrow keys on the
  alternate screen.
- Routed input works again after a pane reattaches. Overlapping replacements
  and renewals can no longer leave a late reply on the wrong activation.
- Each control-leg geometry reply reaches the request that earned it. A
  refused release no longer takes the next claim's reply slot. The wire is
  unchanged.
- A routed holder's last grid lands when its claims overlap during a drag,
  instead of leaving the PTY at the first of the sizes.
- Terminal replies go through a bounded, ordered mailbox independent of the
  user-input queue. A saturated input queue no longer holds them back, and
  termination bypasses it.
- A write the terminal's program never reads, such as a large paste, no
  longer keeps its session alive.
- Terminal pixels survive pane transitions: workers mount with the surface's
  real geometry and keep their bitmap scale across a resize. Split groups
  equalize when a pane is removed.
- The prebuilt `ghosttead` daemons build against rustls 0.23.46, rustls-webpki
  0.103.16, quinn-proto 0.11.19, and webpki-roots and webpki-root-certs 1.0.10.
  These fix RUSTSEC-2026-0338 to -0342, -0346 to -0349 and -0381 to -0383 in
  the TLS and QUIC stack under the Truffle mesh transport. Crates.io consumers
  resolve their own versions.

### Compatibility

- **Rust consumers must move their `truffle-core` pin** to `=0.7.19`. Every
  crate sharing an application-owned Truffle node must resolve the same
  version. Swift consumers get Truffle 0.7.19 through Ghosttea's exact pin.
- This is a 0.x minor release, also because public Rust structs gain fields,
  which breaks downstream exhaustive struct literals:
  - `ghosttea_config::RendererConfig` and `TerminalPresentationConfig` gain
    `minimum_contrast` and `light_adaptation`;
  - the frame's style records carry a `StylePalette`;
  - `TextSnapshot` carries shaped rows.
- The wire stays compatible. Section 13 is additive and TRF1 remains version
  1: older decoders skip it and render the same RGB, and it is omitted when no
  style has palette provenance. Older clients validate only the renderer
  fields they know.
- `takeGeometryOnFocus` defaults to `false`, so hosts that do not opt in see no
  change in who holds the seat.
- The Apple native artifact is rebuilt for this release, so Apple devices get
  section 13 and the new settings.

## 0.12.0 - 2026-09-25

### Added

- Terminal frames carry link targets in a new TRF1 section 12: explicit OSC 8
  destinations, plus URLs and file or folder paths matched in the visible text,
  each with the viewport cell spans it covers, including wrapped and Unicode
  text. OSC 8 destinations take precedence over URL-looking labels.
  `@vibecook/ghosttea-frame` exports `decodeLinkTargets` with the
  `TerminalLink` and `TerminalLinkSpan` types.
- React hosts that supply `platform.openExternal(url)` get modifier links:
  holding Command on macOS, or Ctrl elsewhere, underlines the link under the
  pointer, and a click opens it. A successful click is consumed before TUI
  mouse reporting; releasing the modifier, window blur, dragging, and changing
  terminal output cancel an in-progress click. The underline overlay works with
  both WebGPU and Canvas rendering. The runtime also exposes
  `links(sessionHandle)`, `openLink(uri)`, and a `link-targets` event.
- Path matching recognizes absolute paths, `~/`, `./`, `../`, `$HOME/`, and
  `$PWD/` prefixes, quoted paths containing spaces, the `~/…` directory in
  Codex's footer, and relative source references such as `src/main.rs:42:10`
  or `../shared/lib.rs#L42`. A line or column suffix is highlighted but is not
  part of the opened `file://` URL. Relative paths resolve against the shell's
  latest OSC 7 working directory, falling back to the session's launch
  directory, and `~` against the launch environment's `HOME` (or
  `USERPROFILE`). Embedders driving `TerminalModel` directly supply that
  context with `TerminalModel::set_link_context`.
- Electron hosts open links through `installGhostteaLinkHost` from
  `@vibecook/ghosttea-electron/main` and `createGhostteaLinkBridge` from
  `@vibecook/ghosttea-electron/preload`. The main-process handler rejects
  subframe senders and any sender its trust callback refuses, and both sides
  validate destinations with the new `terminalLinkUrl` from
  `@vibecook/ghosttea-protocol`, which accepts only `http`, `https`, `mailto`,
  `ftp`, `ftps`, and absolute `file://` URLs. File links open in the operating
  system's default application.
- `link-url` is now applied configuration, default `true`. `link-url = false`
  turns off automatic URL and path matches while OSC 8 links stay clickable,
  an empty value restores the default, and an invalid value is diagnosed as an
  error. Clients receive it as the optional `renderer.linkUrl`.
- `GhostteaWorkspace` accepts `splitSizing`. `"halves"`, the default, splits
  the active pane in two; `"equal"` rebalances the row or column that receives
  the new pane so its members share it equally, counting a perpendicular
  subtree as one member that keeps its own ratios. `SplitSizing` is exported
  from `@vibecook/ghosttea-react/workspace`.
- `GhostteaWorkspacePlatform.backdropBlur` accepts an optional
  `GhostteaBackdropBlurBridge` (`load`, `save`, `subscribe`), exported from
  `@vibecook/ghosttea-react/workspace`. When a host supplies one, Appearance
  settings shows a Background blur switch. The desktop application uses it for
  a native macOS window blur that is on by default, persisted per profile, and
  applied to every open window as soon as it changes.

### Changed

- Local sessions report their launch working directory as `cwd` from creation,
  instead of `null` until the shell reports one with OSC 7. Terminal metadata
  falls back to it the same way.

### Fixed

- Rapid cross-pane activation no longer lets a stale request move focus. A
  workspace keeps one pending animation-frame focus request, replaces it on the
  next activation, and cancels it when the workspace deactivates or unmounts.
- A pane remounted by a split reclaims the resize seat it held. A split
  re-parents the active pane's surface under a new view id, and a local
  session's legacy `control-changed` frame cannot report an empty seat, so the
  split pane stopped following resizes. The runtime now clears its cached
  controller when one of its own views detaches while holding the seat, and
  offers the seat to the session's remaining views.
- A pane hidden by a zoom resizes again when the zoom lifts. Releasing control
  no longer clears the view's control epoch: the daemon had kept the seat all
  along, and the missing epoch made the reclaim fail the
  one-claim-per-attachment guard.
- WebGPU rendering extends edge-cell backgrounds through the canvas padding and
  any fractional trailing cell. Edges come from the committed frame's grid
  rather than the canvas size, and the original rectangle is expanded rather
  than overlaid, so translucent backgrounds are not blended twice.
- The prebuilt `ghosttead` daemons build against rustls 0.23.45, which fixes
  RUSTSEC-2026-0285 (TLS 1.3 handshake messages accepted across encryption
  level boundaries) in the TLS stack under the Truffle mesh transport, and
  against chacha20 0.10.2 in place of the yanked 0.10.1. Crates.io consumers
  resolve their own versions.

### Compatibility

- This is a 0.x minor release because adding public fields to Rust structs is
  source-breaking for downstream exhaustive struct literals, the same reason
  0.10.0 was one. `ghosttea_core::frame::TextSnapshot.links` and
  `ghosttea_config::RendererConfig.link_url` are new. Update such literals to
  set them; `links: None` encodes a frame without link targets.
- The wire stays compatible. Section 12 is additive and TRF1 remains version
  1: the 0.11.x decoders (TypeScript `decodeFrame`, the React render worker,
  and Swift `RetainedTRF1State`) select sections by kind and skip it.
  Configuration JSON stays compatible in both directions: `link_url` has a
  serde default of `true` when `linkUrl` is absent, and 0.11.x clients
  validate only the renderer fields they know.
- Link targets need a 0.12.0 daemon. Producers without link metadata,
  including older daemons and logical replicas, omit section 12, and their
  terminals show no links.
- `platform.openExternal` is optional. Without it the runtime reports no
  links, so they never surface: nothing is underlined or opened.

## 0.11.1 - 2026-08-23

### Added

- Routed React hosts can supply `getSession` for the existing frame-driven
  metadata cadence. Routed frame commits now coalesce exact-summary reads at
  200 ms, prevent overlapping reads for a session, and reject stale completions
  after a newer event, registration, exit, or removal.
- `@vibecook/ghosttea-react` exports `RoutedSessionEvent` and
  `applySessionEvent` for full-summary, activity, exit, and removal projection.
  Activity and exit use the same CustomEvent ordering as the port transport,
  exit events preserve every termination fact, and removal never terminates or
  invents exit evidence.
- Routed hosts can opt into strict inbound extension messages with
  `onExtensionMessage`. Only unknown tagged objects received after control-leg
  authentication reach the callback, together with authenticated cell and
  connection-set identity; malformed, known-invalid, wrong-leg, binary,
  oversized, and pre-authentication messages retain their protocol close.
- The repository includes a private Electron compositor pipeline lab for
  comparing scene/view architectures and exercising renderer scheduling under
  controlled workloads.

### Compatibility

- All new routed host members are optional. Omitting them preserves 0.11.0
  behavior, and the existing port-pair transport and Ghosttea wire contracts
  are unchanged.

## 0.11.0 - 2026-08-22

### Added

- `ghosttea::ServiceHandle::sessions` now yields a cloneable in-process
  `ServiceSessions` capability over the exact registry and frame hub served by
  the legacy sockets. It supports stable session snapshots and lookup,
  policy-identical spawning, and typed created/exited/removed lifecycle events.
  `Session::spawn_with_private_env_prefixes` is public for hosts that must
  construct a session outside the service policy path.
- `@vibecook/ghosttea-protocol` exports the TPv3 routed-terminal contract:
  grants and tickets, direction-checked tagged messages, RFC 8785 canonical
  grant input, close classification, scene ordering, CRC-32C, and binary
  presentation-envelope framing. A compatibility verifier covers the complete
  published VibeField TP fixture corpus.
- `@vibecook/ghosttea-react` gains an additive `transport: "routed"` mode.
  Main owns activation authority, the pooled control WebSockets, grant renewal,
  independent presentation/input leases, recovery, demand, and geometry CAS;
  the render worker owns pooled frames WebSockets, envelope-before-apply and
  inner-TRF identity validation, cumulative byte credits, bounded seed/catch-up
  staging, atomic swaps, and negotiated resume.
- Terminal surfaces can remove input locally with `inputPolicy="read-only"` or
  `readWrite={false}`, apply themes per view, and read monotonic production
  rendering counters without opening a sample window or draining the GPU.
  Workspace divider drags now expose a throttled live-update/final-commit seam,
  and pane zoom preserves mounted canvases and activation identity.

### Fixed

- Focus is now scheduling state only. It cannot claim resize authority, the
  runtime refuses resize calls without an explicit controller request, and a
  `controlsResize={false}` surface skips observer-driven resize calls as well.

### Compatibility

- The existing UDS control/frame wire and port-pair renderer transport are
  unchanged; port-pair remains the default rollback path.
- The published TPv3 T1 contract has no terminal-input message tag. Routed
  input therefore remains closed unless a host supplies an encoder for an
  extension negotiated with its cell, instead of Ghosttea inventing an
  incompatible wire verb.

## 0.10.1 - 2026-08-18

### Fixed

- Windows inherited-session environment filtering now matches the operating
  system's ASCII-case-insensitive key lookup. Case variants of Ghosttea and
  Terminald built-ins, built-in private prefixes, and host-provided private
  prefixes are removed before a ConPTY child starts; Unix environment names
  remain byte-sensitive.

### Validation

- Windows process-tree custody tests now wait on handles to the exact process
  objects instead of polling reusable numeric PIDs. The ordinary Windows
  release gate therefore proves job-object teardown without PID-reuse false
  positives; this hardening changes the witness, not runtime custody behavior.

## 0.10.0 - 2026-08-18

### Added

- Control protocol 1.15 adds an optional per-session `scrollbackBytes` cap.
  Zero disables scrollback, omission retains the daemon default, values must be
  non-negative JavaScript safe integers, and the effective local cap is echoed
  in session summaries. Clients requesting an override reject daemons older
  than 1.15 instead of pretending an unknown field was enforced.
- Control protocol 1.16 adds stable structured request failures. Both browser
  and Node clients now reject with `GhostteaRequestError`, preserving the
  byte-identical legacy message while exposing `stage`, `code`, and `osError`
  when the daemon can classify them. PTY spawn failures carry typed operating
  system errors; portable-pty open failures honestly identify only the
  `openpty` stage because that dependency has already stringified its errno.
- `ghosttea-vt` now exposes read-only packed-mode lookup, pending-wrap state,
  whole-screen and state-only recovery fragments, complete saved cursors per
  primary/alternate screen, sparse screen-selected row/state snapshots, and
  URI plus explicit/implicit hyperlink identity. These APIs recover inactive
  screens without activating them and preserve hyperlink groups across Ghostty
  page migrations.

### Changed

- `TerminalSnapshot` now carries row wrap/semantic metadata and URI hyperlink
  runs. `TerminalScreenSnapshot` and the new saved-cursor/state types retain
  cursor style, protection, pending wrap, charset, keyboard, prompt, viewport,
  and hyperlink state needed for lossless replacement-terminal recovery.
- Ghostty VT artifacts are content-addressed by the pinned upstream commit,
  exact checksum-locked patch set, and build recipe. Bundles carry those source
  patches, and release tags promote the exact reviewed macOS and Windows
  candidates instead of rebuilding different non-reproducible bytes behind
  recorded checksums. macOS builds still pin Zig scheduling, target CPU, and
  the exact Xcode archive normalizer to minimize host and runner-toolchain drift.

### Compatibility

- This is a 0.x minor release because adding public fields to Rust snapshot
  structs is source-breaking for downstream exhaustive struct literals. Update
  such literals to initialize `TerminalSnapshot.row_metadata` and
  `TerminalSnapshot.hyperlinks`, or use defaults/construction helpers.
- Older daemons remain usable when no per-session scrollback override is
  requested. Their missing session-summary field is accepted; remote replicas
  report `scrollbackBytes: null`. Existing error message and `Error.name`
  behavior is unchanged, while callers may opt into the structured metadata.

## 0.9.4 - 2026-08-16

### Changed

- Local control protocol minor 14 makes application-owner closure a transfer
  transaction. Surviving layout references and owner-aware live view
  attachments are reconciled under the daemon's creation/closure lock before
  the old owner is tombstoned; mirrored sessions move to a live window, while
  only genuinely unreferenced sessions terminate. New Electron clients refuse
  the unsafe owner-close operation against older daemons and limit their
  compatibility cleanup to sessions no surviving window references.
- Managed Electron shutdown is now awaitable. The app keeps control endpoints
  intact until `ghosttead` exits, and a bounded hard kill remains after the
  daemon's ten-second drain allowance. A supervised daemon also watches a
  parent-owned stdin pipe, so an Electron crash or force termination triggers
  the same drain even when no signal or application cleanup runs.

### Fixed

- Unix PTY termination pins the root process's birth identity at spawn and
  revalidates every process and process group at each escalation rung. PID and
  PGID reuse can no longer redirect a late signal into an unrelated process,
  reparented survivors remain discovery roots for later descendants, and
  groups are addressed only inside a proven detached terminal session.
- Closing a pane or native window no longer terminates a session that is still
  mirrored in another surviving pane. The final pane remains the lifecycle
  boundary, including sessions whose original creation window no longer lists
  them in its own current layout.

## 0.9.3 - 2026-08-09

### Fixed

- **A repeat `cargo build` is a no-op again for every crate that links
  ghosttea.** `ghosttea-vt-sys`'s build script declared three paths under its
  own `OUT_DIR` as `rerun-if-changed` inputs — the downloaded release bundle and
  the library and header tree it extracts. Cargo writes the fingerprint
  reference before the script finishes populating `OUT_DIR`, so those paths were
  unconditionally newer than it: the unit invalidated itself on every build,
  re-downloaded and re-extracted the artifact, and dragged `ghosttea-vt`,
  `ghosttea-core`, `ghosttea`, and the embedding crate through a full recompile
  behind it. Each declaration is now made where the artifact's provenance is
  known, so only genuine inputs are declared — a caller's
  `GHOSTTEA_GHOSTTY_VT_BUNDLE` file, a `GHOSTTY_VT_PREFIX` tree, or a repository
  install tree — and never the script's own output. The downloaded bundle needs
  no declaration of its own: `artifacts.json`, already an input, pins its URL,
  size, and SHA-256, so the manifest is a complete fingerprint of those bytes.
  Verification is unchanged, every byte is still checked, and the environment
  contract is untouched; embedders consume the fix by bumping the pin. Builds
  from a repository checkout never showed the symptom, which is why it survived
  to 0.9.2 — only consumers taking the download path were affected.
- A repository install tree for a target marked `reproducible: false` now
  relinks when its static archive changes. The library was previously declared
  as an input only on the path that also checksummed it, so on those targets a
  local Ghostty rebuild left the stale archive linked.

## 0.9.2 - 2026-08-05

### Changed

- **Rust consumers must move their `truffle-core` pin.** Ghosttea now pins
  `truffle-core = "=0.7.12"`, up from `=0.7.11`. The pin is exact by design —
  every crate sharing an application-owned Truffle node must resolve the same
  version and source so its `Node` type is identical — so a consumer still
  pinned to `=0.7.11` cannot resolve alongside this release and must move too.
  That is a loud resolver error rather than a silent type mismatch, which is
  what the exact pin is for. The upgrade itself carries a single sidecar fix
  confining static routes to a rooted filesystem and records no breaking API
  changes.
- Advance the Swift package lock to the `truffle-v0.7.12` tag. Every hash-locked
  input is byte-identical at the new revision — the Truffle license, the
  TailscaleKit binary artifact URL and checksum, and the pinned libtailscale
  revision — so only the recorded revision string differs.

## 0.9.1 - 2026-08-04

### Added

- Embedding hosts can pass `effects` to `GhostteaWorkspace` alongside `theme`,
  giving each viewer independent shader selection and animation without writing
  visual preferences into a shared Ghostty configuration document. An omitted
  prop retains the existing config-derived behavior, and effects remain isolated
  per rendered surface even when multiple viewers attach to one session.
- The theme catalog, catalog source and revision, built-in themes, shader
  metadata, unavailable-upstream list, and appearance types are now documented
  as the supported UI-independent host appearance contract. Export shapes are
  semver-protected while catalog contents and shader availability remain
  explicitly revisioned and extensible.

### Changed

- Semantically equivalent host effect objects retain a stable renderer value,
  preventing parent rerenders from causing redundant terminal invalidations.
  Animated effects continue to honor the existing WebGPU focus and occlusion
  gate, so hidden workspaces schedule no shader frames.
- The SwiftPM native target is republished as
  `ghosttea-apple-native-9aaf82fbe5d3` from the exact 0.9.1 sources. Native
  provenance inputs now trigger the published-artifact audit directly, and the
  workflow rejects publication outside the protected `release/*` convention
  before starting an expensive Apple build.

## 0.9.0 - 2026-08-03

### Added

- A shared terminal-appearance system for desktop and iOS. Settings now expose
  terminal-layer background opacity, a pinned catalog of 602 Ghostty-compatible
  color themes, and four distributable shader ports: Better CRT, CRT, VHS, and
  Sparks from Fire. WebGPU and Metal use the same configuration semantics,
  including animated effects and transparent cell backgrounds, while preserving
  each platform's native renderer and lifecycle.
- Advanced Ghostty configuration editing on both app tracks. The raw editor
  validates and applies changes continuously, reports line-specific diagnostics,
  and supports importing the local Ghostty config or another file and exporting
  the result. A friendly editor covers the commonly supported colors, opacity,
  typography, scrollback, padding, and keybinding fields with controls such as
  native color pickers, while retaining unknown raw configuration entries.
- License and provenance metadata for the bundled theme catalog, shader ports,
  and additional symbol/text-presentation fonts. Upstream shaders without clear
  redistribution terms remain named but unavailable instead of being silently
  redistributed.

### Changed

- A shared session now carries terminal semantics rather than the host's visual
  choices. Desktop keeps its own theme, opacity, and shaders, while an attached
  iPhone consistently renders that same session with the phone's local settings.
  Indexed and default cell colors remain distinguishable across the compact
  protocol so either viewer can resolve them through its own palette.
- The iOS terminal surface now matches desktop interaction more closely:
  controller takeover resizes the PTY to the phone viewport, touch scrolling has
  momentum, and a selection remains anchored to terminal rows while content
  scrolls. Completing a native long-press selection uses the terminal selection
  RPC and places the selected text on the iPhone clipboard.
- The macOS Electron window again exposes visible native title-bar chrome and
  traffic-light controls while preserving the draggable region and clickable
  settings control.

### Fixed

- Terminal symbols such as text-presentation emoji, mathematical glyphs, and
  status marks render through deterministic bundled fallbacks on iOS instead of
  becoming colorful emoji or missing-glyph boxes.
- A terminal whose process exited could deadlock during its final refresh when
  selection publication tried to snapshot a still-locked model. The refresh now
  releases the model guard before executing update effects, so exit events and
  cleanup complete on macOS and Windows.

## 0.8.0 - 2026-08-01

### Added

- Saved workspace layouts survive an application restart. `GhostteaWorkspace`
  persisted geometry plus a session id per pane and silently dropped any pane
  whose session was no longer alive — after a restart that was every pane, and
  the whole saved layout resolved to nothing. Two optional props close the
  gap: `paneMeta` attaches durable, embedder-defined data to a pane as it is
  persisted, and `onRehydratePane` is asked — before the split collapse — to
  supply a live replacement session for a pane whose saved session is gone.
  A revived pane keeps its exact place, splits, and saved ratios, because
  Ghosttea keeps doing the restoring; the embedder only answers what session
  goes where. Dead panes resolve concurrently and apply in tree order, and
  declining (or failing) falls back to the previous drop-and-collapse. With
  the props unset, the persisted document and restore behavior are unchanged
  byte for byte, so no schema version bump. (#48)

### Changed

- The GhostteaKit native artifact is republished as
  `ghosttea-apple-native-e464e4ac38c4` and pinned by the root `Package.swift`.
  Content addressing covers the crate manifests compiled into the artifact,
  so the workspace version bump moves the digest even though no Rust source
  changed in this release.

## 0.7.0 - 2026-08-01

### Added

- Remote sessions survive their host going away. A per-session lifecycle —
  live, synchronizing, reconnecting, suspended, ended with a reason — replaces
  the frozen replica and silently discarded keystrokes that an outage used to
  leave behind. Reconnection is automatic with full-jitter backoff, resume is
  same-tick when the host returns, and input outside live is rejected with
  visible feedback rather than queued against a session that may have moved on.
- Outage detection in seconds instead of half a minute. Reconnect-capable
  peers run an idle-triggered heartbeat: a quiet connection is probed after
  3 s of silence and declared dead at 6 s, scoped per connection incarnation
  so a replayed or misdelivered pong can never vouch for a broken link.
  Measured on a real tailnet, detection fell from 24.0 s to 3.5 s. Busy
  connections never probe, and pre-0.7 peers keep the advertisement path.
- Reconnection cannot resurrect the past. Every attach attempt carries an
  ordered generation fenced by connection-id watermarks, the host enforces the
  attachment epoch uniformly across input, resize, control, cleanup, and state
  streams, and a superseded handler can neither publish stale state nor detach
  its successor. Sessions that end while a viewer is away report why —
  bounded tombstones distinguish a process that exited from a session that was
  closed, hosts say goodbye on clean shutdown, and a restarted host reads as
  host-restarted rather than a mystery outage.
- Terminal control changes hands without fights. The controller carries an
  always-present revision, clears are announced rather than silent, and
  reclaiming control after a reconnect compares-and-swaps against the observed
  revision — a pane that lost a race is told who won instead of stealing the
  seat back. Deliberate user claims keep last-write-wins semantics.
- iOS parity. The compact transport speaks the same reconnect protocol —
  takeover, heartbeat, typed attach rejections, goodbyes — and GhostteaKit
  gains a per-attachment lifecycle actor with the same fencing, orderly
  background suspend on scene phase, reconnect banners with honest end
  reasons, and copy that extracts from the retained frame while offline.
- A cross-language interop suite. A real Rust compact host and the real Swift
  client meet over loopback TCP in CI-runnable tests covering takeover
  recovery from a frozen host, a legacy pairing left unprobed, fenced control
  claims, selection round-trips, and the shutdown goodbye — each side proven
  against the other rather than against its own expectations.

### Changed

- Tunnel protocol minor 6, negotiated per connection with the hello now
  answering the computed minimum on both transports — the two ends of a
  mixed-version connection previously disagreed about what they had agreed
  on. Mixed pairings degrade to the pre-0.7 behavior by construction.
- Local control protocol minor 13. Control claims can carry an expected
  revision, and a fenced claim that loses receives the new control-rejected
  answer naming the winner; a daemon below 13 never sees the field and keeps
  unconditional claims.
- Host QUIC identity is bound to the tailnet's own WhoIs answer instead of a
  source-address registry lookup that rotted for relay-routed peers, closing
  0.6's documented within-tailnet impersonation caveat.
- Session listings report attachable from session state — it was hardcoded
  true — and ghosttead drains on SIGTERM/SIGINT, announcing shutdown to
  connected viewers before sessions end and reporting whether the goodbye
  went out.
- The GhostteaKit native artifact is republished as
  `ghosttea-apple-native-6672c03dfd43` — the first published through the
  CI-authoritative attested pipeline rather than a workstation. Four phases of
  reconnect work compile into every slice, so the Apple plane needed rebuilt
  bytes rather than only a version bump; the root `Package.swift` pins the new
  content digest.

## 0.6.2 - 2026-07-30

### Fixed

- Shifted keys send the character the keyboard layout produced. The key encoder
  reported that the layout consumed no modifiers, and Ghostty sends a key's text
  verbatim only when the modifiers left after removing the consumed ones are
  empty — so every shifted keypress looked like a modified one and fell through
  to an escape sequence keyed on the _unshifted_ codepoint. `Shift`+`/` encoded
  as `CSI 47;2u`, which is "the `/` key plus shift", and a client that cannot map
  a keycode back through the layout inserted `/` for `?`.

  Nothing showed this in a plain shell, because the fast path that sends text is
  only bypassed once a client enables the Kitty keyboard protocol. Clients that
  request alternate-key reporting recovered the character from the `47:63`
  alternate; clients that request only escape-code disambiguation had nothing to
  recover from. Letters were unaffected either way, since a client can uppercase
  those itself — punctuation cannot be derived without the layout, so `?` `!` `@`
  `~` `|` `:` `"` and the shifted digits were all affected.

  Shift is now reported as consumed exactly when the layout translated it into
  different text. The escape sequence still reports every modifier actually held,
  so genuinely modified keys are unchanged.

- The cursor no longer parks in the top-left corner while scrolled up.
  libghostty answers "do the terminal modes show a cursor" and "is the cursor
  inside the rows being rendered" separately, documenting the position as
  undefined when the second is false. Both were forwarded as one, so scrolling
  the cursor into the scrollback drew it at (0, 0) until the viewport returned to
  the bottom.
- `CSI 0 q` no longer stops the cursor blinking for the rest of the session. A
  blinking cursor is this terminal's default, but libghostty resolves both
  `CSI 0 q` and a terminal reset against a separate default-blink option that is
  off unless set, so the default survived only until the first program asked for
  the default cursor. An explicit request for a steady cursor is still honored.
- Terminating a Unix session whose background children hold the PTY slave now
  concludes. The reader never saw end of file, so the exit was never observed, no
  session-exited event fired, and three threads plus the terminal model leaked
  per session. The reader now polls the master alongside a shutdown pipe, the
  escalation signals the foreground process group as well as the root group, and
  it waits on an exit latch rather than fixed sleeps.
- Session creation no longer serializes globally behind the closed-owner mutex,
  closing an owner no longer holds that mutex across mesh network calls, and one
  failed termination no longer strands the owner's remaining sessions.

### Changed

- Control protocol 1.8. A client that lags the event stream now receives an
  events-lost notice instead of having events silently dropped, the event channel
  is deeper, and the control forwarder re-announces current state after a lag.
  The React runtime reconciles against `list-sessions` on that notice, retiring
  sessions whose exits were lost.
- Mesh discovery commands run off the connection loop so a slow peer cannot
  stall input queued behind them, both listeners time out unauthenticated
  connections, frame publishing shares one buffer instead of copying, and the
  supervisor escalates to `SIGKILL` when the daemon outlives `SIGTERM`.
- The GhostteaKit native artifact is republished as
  `ghosttea-apple-native-c134a0bb09d6`. The VT shim carrying the three fixes
  above compiles into every slice, so the Apple plane needed rebuilt bytes rather
  than only a version bump. Artifact bytes are never replaced in place, so this
  is a new content digest under a new tag, and the root `Package.swift` pins it.

## 0.6.1 - 2026-07-29

### Fixed

- GhostteaKit can be consumed by version. 0.6.0 pinned Truffle by bare Git
  revision, and SwiftPM forbids a version-resolved package from depending on a
  revision-pinned one, so every `from:`/`exact:` consumer — including the usage
  example 0.6.0 shipped — failed to resolve:

  ```
  package 'ghosttea' is required using a stable-version but 'ghosttea'
  depends on an unstable-version package 'truffle'
  ```

  Only `revision:` consumers worked. The pin is now
  `.package(url:exact:"0.7.11")`, which resolves the same commit through
  Truffle's plain `v0.7.11` tag, so the build is byte-for-byte what 0.6.0
  resolved — the artifact digests and release BOM are unchanged. `exact:` rather
  than `from:` keeps Truffle's lockstep discipline.

  Nothing caught this before release because both surfaces that were exercised
  are exempt from the rule: `apple/GhostteaApp` consumes the package by relative
  path, and resolving the repository _as the root package_ is not a
  consumed-by-version resolution. The App Store readiness gate now asserts the
  resolved pin carries a version, so reverting to a revision pin fails the
  release instead of silently breaking semver consumption again.

## 0.6.0 - 2026-07-29

### Changed

- **Breaking for Rust consumers.** `ghosttea-truffle` now pins
  `truffle-core = "=0.7.11"`, up from `=0.7.8`. The pin is exact by design —
  every crate sharing an application-owned Truffle node must resolve the same
  version and source so its `Node` type is identical — so a consumer still
  pinned to `=0.7.8` cannot resolve alongside this release and must move too.
  That is a loud resolver error rather than a silent type mismatch, which is
  what the exact pin is for. The Swift package follows the same revision.

  0.7.9 adds transport-derived caller identity (`whois(addr)`, node serve
  headers, QUIC accept identity). 0.7.10 replaces value-correlated sidecar RPC
  waiters with a reply broker keyed on request id, fixing an event burst that
  could surface a misleading timeout, two concurrent port-0 listens stealing
  each other's confirmations, and a synchronous failure burning a full 10s
  timeout. The QUIC peer handshake is unchanged between these releases, so this
  does not move the wire between an already-attached phone and desktop.

### Added

- GhostteaKit resolves as a SwiftPM URL dependency. It could previously only be
  consumed by relative path, because its manifest lived in a subdirectory and
  both the native XCFramework and the parity fonts were gitignored — and since
  `GhostteaCore` depends on both, a clean checkout failed at package-graph load
  for every product, including the pure-Swift ones. A root `Package.swift` now
  sources the XCFramework from a checksum-verified release asset, and the fonts
  ship in the tree.

  ```swift
  .package(url: "https://github.com/vibecook-dev/ghosttea.git", from: "0.6.0"),
  .product(name: "GhostteaTerminal", package: "ghosttea"),
  ```

  The dependency identity is `ghosttea`, which SwiftPM derives from the URL.
  The artifact is published under a content-addressed tag rather than a release
  version, because `.binaryTarget(url:checksum:)` needs a checksum already valid
  at the commit SwiftPM resolves and release assets are built after their
  release commit; only a change to the native sources moves it.

## 0.5.2 - 2026-07-28

### Fixed

- `@vibecook/ghosttead` works when a bundler inlines it. The resolver's
  direct `node_modules` walk runs from wherever the code actually sits, so a
  bundle under pnpm's layout found no platform package — and the failure was
  misreported as a pruned optional dependency. Resolution now recovers by
  locating the installed `@vibecook/ghosttead` from the bundle's own
  position and resolving the platform package from that directory's real
  path; only when the package itself is unreachable does it fail, naming
  bundling as the cause and `external` and `GHOSTTEAD_BIN` as the ways out.
- `@vibecook/ghosttead` and `@vibecook/ghosttea-native-tabs` can be
  `require()`d. Both packages exported only an `import` condition, so a
  CommonJS Electron main bundle could not consume them even when marked
  external. Their exports now carry a `require` condition for the same ESM
  module, which Node 22.12+ loads natively.

## 0.5.1 - 2026-07-28

### Fixed

- The prebuilt `ghosttead` daemon links harfbuzz statically. 0.5.0's macOS
  binary linked `/opt/homebrew/opt/harfbuzz/lib/libharfbuzz.0.dylib` and
  aborted in dyld on any machine without that formula, which is every machine
  0.5.0 promised would need neither this repository nor a toolchain. The cause
  was `harfbuzz-sys` probing pkg-config unless `HARFBUZZ_SYS_NO_PKG_CONFIG` is
  set: the release runner carries harfbuzz, so it linked against a prefix only
  the builder has, while a developer machine without the formula falls through
  and links the vendored source. The release now sets that variable on both
  platforms, so what ships no longer depends on what the runner happens to
  have installed.
- The release asserts that the daemon links nothing outside `/System` and
  `/usr/lib` before publishing it. Running the daemon on the runner that built
  it cannot catch a missing library that the runner itself supplies, so this
  gate checks the linkage instead — for every dependency, not only harfbuzz.

## 0.5.0 - 2026-07-27

### Added

- The `ghosttead` daemon ships prebuilt on npm. `@vibecook/ghosttead` resolves
  the binary for the current platform from `@vibecook/ghosttead-darwin-arm64`
  or `@vibecook/ghosttead-win32-x64`, honors the `GHOSTTEAD_BIN` override, and
  fails closed with the reason when it cannot resolve. Desktop consumers no
  longer need this repository checked out beside them, or a Rust toolchain.
- The macOS native window-tab ordering addon ships prebuilt as
  `@vibecook/ghosttea-native-tabs`, one universal (arm64 + x86_64) N-API
  binary that loads in every Node and Electron. Off macOS its exports return
  null, which is the contract consumers already code to.
- `ghosttead --version` prints the release the binary came from — its first
  and only argument; configuration stays entirely in the environment.
- A post-publish smoke workflow installs the published version from the
  registry on macOS, Windows, and Linux, runs the daemon, and loads the
  addon, so a release is verified as consumers receive it, not only as CI
  built it.

## 0.4.0 - 2026-07-25

### Added

- Support Windows as a desktop target. The pinned Ghostty VT core is now built
  and published for `x86_64-pc-windows-msvc`, and the same release gate runs on
  a Windows runner.

### Changed

- **Breaking.** `TerminalServiceListeners::new` takes `ipc::Listener` values
  instead of `tokio::net::UnixListener`. Windows has no filesystem socket that
  a client can dial, so the control and frame channels are named pipes there
  and the listener type had to stop naming one platform's transport. On Unix
  `ipc::Listener` converts from a `UnixListener` through `From`, so a host that
  binds its own socket adds `.into()`.
- A host supplying its own listeners now calls `ipc::remove_stale_endpoint`
  before binding, which is what `TerminalService::bind` has always done on its
  behalf. Only Unix has anything to remove; skipping it left a restarting
  embedder binding onto its own stale socket.

### Fixed

- Windows sessions report their exit. ConPTY holds its output pipe open until
  the pseudoconsole closes, so no session ever left the registry or delivered an
  exit code.
- Terminating a session reaches everything it started rather than only the
  process the PTY spawned.

## 0.3.0 - 2026-07-24

### Changed

- Pin the registry release of Truffle 0.7.6, replacing 0.7.2. Applications
  sharing an application-owned Truffle node must resolve the same version.
  The upgrade carries the Apple mesh runtime, accepted-peer identity, and
  listener-teardown fixes from 0.7.3 through 0.7.6, and introduces no
  breaking API changes.
- Advance the Swift package lock to the `truffle-v0.7.6` tag. Every
  hash-locked input—the TailscaleKit privacy manifest, libtailscale patch,
  materializer contracts, and pinned libtailscale revision—is byte-identical
  to the previous lock.

## 0.2.0 - 2026-07-23

### Added

- Separate Node, Electron, and React integration packages.
- Mounted-or-pinned frame subscriptions with explicit renderer-side session
  unregistration.
- Negotiated renderer/worker frame credits, targeted gap recovery, and bounded
  resynchronization concurrency.
- Catalog generations and bounded renderer glyph/style retention.
- Native and renderer lifecycle churn coverage, including process RSS and thread
  guardrails.
- Always-on desktop release, minimum-Rust, packaging, and dependency-audit CI
  gates.

### Fixed

- Release all per-session input and activity actors after natural PTY exit.
- Bound closed-owner and frame-gap lifecycle archives without steady-state
  allocation.
- Prevent inactive sessions from continuing to receive and decode terminal
  frames.
- Cap performance-measurement samples and retained CPU glyph pixels.

### Performance

- Preserve frame bytes through native fanout with shared ownership.
- Coalesce transport pressure behind byte credits without regressing the
  established native benchmark threshold.

## 0.1.0

- Initial Ghosttea protocol, frame decoder, browser client, Rust terminal
  service, and pinned Ghostty VT artifact.
