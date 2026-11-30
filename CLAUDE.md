# Working in BSEngine

A Rust game engine (wgpu + Bevy ECS + Rapier + deno_core/V8), with an editor, a
scripting API, and 11 playable projects under `games/`. `README.md` covers what
the engine *does*; this file covers what it costs to work on it safely.

Everything below was learned by getting it wrong first. The commands are the
ones CI actually runs — if a command here disagrees with your instinct, the
command is right.

---

## Build and test

**Everything is inside the tree.** Dependencies build from `vendor/` (every
crate, as crates.io serves it; `.cargo/config.toml` replaces the registry with
it) and the output goes to Cargo's default `target/` — one per worktree, and
`git worktree remove` takes it with the worktree. No `CARGO_TARGET_DIR`, no
registry cache. `.cargo/config.toml` also sets `RUST_MIN_STACK`.

**After any change to `Cargo.lock`, re-vendor and commit the result:**

```bash
cargo vendor --locked vendor   # ignores the source replacement: fetches from crates.io
git add vendor Cargo.lock
```

CI's first Ubuntu step fails if `vendor/` is not exactly what `Cargo.lock`
names. Two rules keep the vendored bytes exact, and both are needed: the last
line of `.gitattributes` (`vendor/** -text` — 793 vendored files have CRLF,
which `*.rs text eol=lf` or autocrlf would rewrite) and the last line of
`.gitignore` (`!/vendor/**` — `target/`, `build/` and `*.out` patterns above it
matched 196 vendored files). A file either rule touched fails the build on its
crate's `.cargo-checksum.json`.

**Re-vendoring on Windows drops executable bits.** With `core.filemode=false`
every *new* file is committed as `100644`; the checksums do not cover modes, so
the build stays green locally and only CI's Ubuntu vendor check sees it (321
scripts, the first time). Copy the bits from the `.crate` tarballs
(`tar -tvzf` in `$CARGO_HOME/registry/cache`) with
`git update-index --chmod=+x --stdin`.

Why the output used to live outside: `v8`'s build script makes a `gn_root`
symlink when its source and its output are on different drives, which a
normal Windows account may not do (`symlink_dir failed: Os { code: 1314 }`).
With the source in `vendor/`, both are in this tree on every machine --
*if the drive letter is spelt the same*: `v8`'s check compares path
prefixes case-sensitively, so cargo started from a lowercase `e:\…` (VS
Code's working directory, and a Git Bash `cd /e/…`) puts `target/` on
"another drive" than the canonical `E:\…\vendor` and fails with
`Failed to create symlink` (2026-11-30). `cd E:/…` first. Two
build scripts still download at build time (into `target/`, never
committed): `v8`'s prebuilt library (`RUSTY_V8_ARCHIVE` points it at a local
copy) and `mach-dxcompiler-rs`'s static DXC.

```bash
cargo build --all

# Two invocations, not one. bsengine-editor shares a process with V8 badly:
# run concatenated with the rest of the workspace, its reflection-heavy suite
# overflows the stack. Split, both pass.
cargo test --workspace --exclude bsengine-editor   # ~2,808 tests (2026-10-29)
cargo test -p bsengine-editor                      # 356 tests (2026-10-29)

cargo +nightly fmt --all                           # nightly, see below
cargo clippy --all-targets                         # --all-targets matters
cargo run -p bsengine-catalog --bin catalog -- --check
```

**`cargo +nightly fmt`, not `cargo fmt`.** `.rustfmt.toml` uses `ignore = [...]`,
which is a nightly-only option. On stable it is silently not applied, and your
"formatted" tree then fails CI.

**`clippy --all-targets`, not `cargo build`.** `cargo build` does not compile
`#[cfg(test)]` at all, so a test module that does not compile builds green
locally and fails in CI.

**V8**: the `v8` crate downloads a large prebuilt archive. CI caches it and
points `RUSTY_V8_ARCHIVE` at the file; locally, set the same variable if you
have one already downloaded, or expect a slow first build.

### Running a game

```bash
cargo run -p bsengine-runtime -- games/mini-arena           # windowed
cargo run -p bsengine-runtime -- games/mini-arena --frames 5 # quit after N frames
cargo run -p bsengine-runtime -- --test games/mini-arena    # headless test mode
cargo run -p bsengine-runtime -- --package games/mini-arena --mode loose|pak|single

# In a browser: a page + game.pak + pkg/ (the wasm runtime) in <project>/dist-web.
# Needs the wasm32 target and wasm-bindgen-cli at Cargo.lock's version (the
# script checks). Serve the folder; file:// cannot fetch the module.
scripts/build_web.sh games/mini-arena [out-dir] [--debug]
node scripts/web_smoke.mjs games/mini-arena/dist-web  # headless Chrome/Edge; WEBGPU_ADAPTER=swiftshader with no GPU

# On Android: a NativeActivity APK in <project>/dist-android. Needs the Rust
# target, ANDROID_HOME (build-tools, a platform), the NDK and libclang
# (LIBCLANG_PATH) -- scripts are QuickJS there, its bindings generated per target.
scripts/build_android.sh games/mini-arena [out-dir] [--debug] [--bundle] [--abi arm64-v8a|x86_64|x86[,...]]
adb logcat -s bsengine                                 # the game's log
# A release build is signed with the key `[android] keystore`/`key_alias` names
# (passwords: BSENGINE_ANDROID_KEYSTORE_PASSWORD, BSENGINE_ANDROID_KEY_PASSWORD),
# else with the debug key -- installable, not publishable.
# --bundle makes the .aab Google Play takes instead (bundletool, pinned and
# fetched into target/; BUNDLETOOL_JAR overrides), jarsigner-signed by the same
# rule. Install one locally with the build-apks/install-apks lines it prints.

# On iOS (macOS with Xcode only; there is no Mac here, so every iOS build
# and run is CI's macOS job). Scripts are QuickJS, as on Android. The minimum
# iOS is .cargo/config.toml's IPHONEOS_DEPLOYMENT_TARGET (15.0).
scripts/build_ios.sh games/mini-arena [out-dir] [--sim|--device] [--debug]  # a .app
scripts/build_ios.sh games/mini-arena [out-dir] --xcode [--debug]  # an Xcode project
# `[ios]` in project.toml: bundle_id, version, build, team_id (checked by every
# --package). For a device, open the .xcodeproj, pick a Team (or set team_id),
# and Run -- signing is Xcode's, as in Unity's/Unreal's/Godot's exports.
# Never verified here: a real Apple GPU, signing with a team, TestFlight.
```

The iOS Simulator in CI (`simctl`) has traps that cost a run each:
`simctl` calls stall for about two minutes while a debug app starts, so
time things from the app's own `Documents/<name>/logs/game.log`, not from
the console or from launch; the first frame blocks the main thread ~16 s
compiling pipelines, and a background/foreground sent then is never seen;
`simctl launch` of a running app brings the *same* process forward, of an
ended one starts a new one (compare PIDs); and Actions' bash is
`-eo pipefail`, so `x=$(grep … | head -1)` that matches nothing ends the
step. `simctl` cannot inject touches.

An emulator needs an image whose Vulkan wgpu accepts: android-35
`google_apis;x86_64` with `-gpu host` draws; android-30 x86 has no Vulkan
adapter, and the android-37 16 KB preview image crash-loops its system
server. On that android-35 image a `--debug` APK dies two seconds in with
SIGSEGV inside the emulator's driver (`vulkan.ranchu.so`,
`vk_common_SetDebugUtilsObjectNameEXT`); build without `--debug` there. Drive
it with `adb shell input swipe x1 y1 x2 y2 ms` and `input tap x y`: they
arrive as real touches.

The renderer runs on OpenGL ES 3.1 too (a device with no Vulkan). To see that
path, build a copy of the project with `[android] graphics_apis = ["gles"]`
and start the same image with `-feature GLESDynamicVersion` (how it was
verified: the translator then reports `OpenGL ES 3.1`); the log's `GPU:` line
says `(Other, Gl)`.
Every GLES fallback also runs on any desktop adapter in `cargo test`, by
turning its `RenderCaps` capability off (`Harness::new_with_caps`) -- the
emulator is where the driver's own behaviour shows, as no desktop GL does.

The browser build's errors are in the page's console, not a terminal, and
Chrome reports WebGPU's — a shader it rejects included — as *warnings* while
the frame keeps counting draw calls. A wasm build that compiles proves
nothing about any of that; `web_smoke.mjs` is what reads the console.

---

## Gates — what CI runs, and how to judge a run

CI runs the same job on **ubuntu-latest, windows-latest and macos-latest**:
fmt, clippy, catalog check, build, the two test invocations, every checked-in
E2E replay, and packaging of every project in both modes. Windows takes about
an hour; the other two are much faster.

### Judge by exit code, never by summary text

Two gates print the same thing whether they pass or fail:

- **clippy**: a `#[deny]` lint surfaces as `error:`, not `warning:`. Counting
  `^warning:` lines says "unchanged" while clippy is failing.
- **catalog**: `--check` prints `checked N components and M ops.` **whether or
  not there are violations.**

So print every gate's status explicitly, and never chain them with `&&` — if
the first fails you want to see the rest anyway:

```bash
cargo +nightly fmt --all;                                    echo "FMT=$?"
cargo test --workspace --exclude bsengine-editor;            echo "WS=$?"
cargo test -p bsengine-editor;                               echo "EDITOR=$?"
cargo run -p bsengine-catalog --bin catalog -- --check;      echo "CATALOG=$?"
cargo clippy --all-targets;                                  echo "CLIPPY=$?"
```

Current baselines: catalog **100 components / 309 ops**; clippy **0 warnings**
(`--all-targets`), so any warning is new.

### A green `cargo test` is not a green CI

- **E2E replays are not `cargo test`.** They are recorded gameplay logs run by
  the runtime binary. Nothing in `cargo test` touches them, so a script or
  scene change can pass the whole suite and break every recording. Run the
  loop locally before pushing changes to scripts, scenes or physics tuning.
  CI also replays them with `--shuffle-seed 1` and `2` (Ubuntu): every
  schedule's *unordered* systems run in a shuffled order, so a recording that
  passes only because two systems happen to run the same way round fails
  there. Add the flag to a local replay to reproduce one.
- **`cargo test` is fail-fast.** One failing crate means later crates never
  run — their results are absent, not passing.

---

## Traps that pass silently

These all produced a green run while being wrong. They are worth memorising.

- **A filter that matches nothing still prints `ok` and exits 0.** Verified:

  ```
  $ cargo test -p bsengine-asset --lib "watcher\|identity"; echo $?
  test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 150 filtered out
  0
  ```

  Two ways to land here. The filter is a **substring match, not a regex**, so
  `"a\|b"` matches no test at all; and a renamed test silently stops running
  under an old filter. **Read the `passed` count, not the word `ok`** — and if
  it is smaller than you expected, that is the failure.
  (`bsengine-runtime` is a library behind a one-line executable since the
  Android build, so `cargo test -p bsengine-runtime --lib` now runs its unit
  tests; it used to exit 101 with "no library targets".)
- **A falling test count is the only sign you measured the wrong tree.** Running
  in the wrong worktree still prints `ok`; it just runs a different branch's
  tests. Print `pwd` with every measurement, and treat "same as baseline" as
  suspicious when you expected a change.
- **A local run is one GPU, and not the one CI has.** With no environment
  variables wgpu picks the discrete GPU on Vulkan; Windows CI has only WARP
  (software D3D12). So D3D12 on real hardware, and any second GPU, are never
  exercised unless you pin them: `WGPU_BACKEND=dx12|vulkan` and
  `WGPU_ADAPTER_NAME=<part of the name>` (the engine logs `GPU: …` at start).
  The first pinned run found a realtime-GI miscompile on a Radeon iGPU under
  D3D12 + DXC that 2,800 green tests and CI could not see
  (`docs/BSENGINE_VS_UNITY_UNREAL.md`, "Platform"; it was naga's loop
  bounding, now off for that one shader). Run GPU-touching tests with
  `--test-threads=1` on a small iGPU: parallel runs lose the device there.
- **`AssetServer` knows an asset by its project path, not by the string a
  component holds.** Components hold the engine form
  (`<ProjectDir>/assets/x.png`); the asset source is rooted at the project and
  keys are `assets/x.png`. `bsengine_asset::load_async` converts; anything that
  calls `load`, `reload` or `get_path_id` on `AssetServer` directly must go
  through `bsengine_asset::asset_key` (or ask the handle for its path), or it
  names an asset the server never loaded: `reload` is then a silent no-op
  (a released texture once waited forever for pixels that were never read
  again). A test that loads an absolute temp path must make that directory its
  `ProjectDir`.
- **A query over every entity sees the resources** (Bevy 0.19+). Each resource
  is an entity marked `IsResource`, and only `Disabled` is filtered by default,
  so a query whose terms are all `Entity` / `EntityRef` / `Option<…>` visits
  them: the editor once listed twenty-odd nameless entities and ClearScene
  despawned the engine's resources. Give such a query `Without<IsResource>`.
- **GPU tests must share one device.** Each `request_device` costs real VRAM;
  a dozen device-creating tests make Windows CI fail with
  `RequestDeviceError(OutOfMemory)` — *in whichever test asked last*, so the
  failure looks unrelated to your change. Share one via `OnceLock`.
- **Performance numbers must come from `--release`.** `cargo test` builds with
  wgpu's validation layers, which cost roughly 7x. A whole optimisation effort
  was once aimed at what turned out to be validation overhead. State the
  profile whenever you state a number.
- **Compare a one-off cost against the state *after* it, not before.** A load
  spike measured against pre-load frames read as a 16ms hitch; measured against
  post-load frames it was −1.59ms. Two designs were built on the wrong reading.

---

## Testing discipline

The suite is the main thing keeping this engine honest, and the recurring
failure is not a test that fails — it is a test that passes without ever
exercising what it claims.

**Mutation-verify anything you assert.** Break the feature on purpose and watch
the test fail. Until you have seen that, a green test is evidence of nothing.
Real examples from this repo: a damping assertion passed with damping deleted;
a mutation collapsing every instance to slot 0 passed 19 suites; disabling
cascade selection passed all 7 pixel tests.

**A mutation that also breaks the observer proves nothing.** If you cannot see
the property without the code that implements it, the test is not observing the
property. Before doubting an assertion, check (1) that the mutation was fair and
(2) that the code under test *runs at all* — count it.

**Assert the fixture's premise in the same test.** The single most common defect
here is a fixture that never creates the conditions the feature needs, leaving a
green test that measured nothing: every entity at the origin, a cloth too stiff
to sag, a camera positioned so cascade 0 is always correct. Assert the premise
("the soft sheet actually sagged") next to the result.

**Ask which side is the hard one.** For most features, one of "it changed" and
"it didn't change" is trivially true. Find the assertion that a do-nothing
implementation would fail.

**Enumerate the public surface.** "Mutation-verified" is a statement about the
assertions that exist. Before calling a feature covered, list its public
surface and ask which *consumer-side* assertion covers each item.

---

## Conventions

- **Branch + PR for everything**; CI green auto-merges. Work in a git worktree
  under `.worktrees/` (gitignored).
- **Comments explain why, and name the failure they prevent.** The existing
  comments are unusually long on purpose — they are the record of what went
  wrong. Match that density; do not trim them to look tidy.
- **Component/op catalogue**: every public `#[derive(Component)]` must be
  registered for reflection (rule R1) or it is invisible to the Inspector, to
  MCP and to reflected scenes. Check ownership with
  `cargo run -p bsengine-catalog --bin catalog -- --concept <word>` *before*
  adding a component or op — the catalogue does not detect duplicates for you.
- **Reflected components**: adding a field is safe when the type derives
  `#[reflect(Default)]`; without it, old scenes break silently.
- **Follow the reference engines.** When designing a feature, look at how Unity,
  Unreal and Godot actually do it rather than inventing options. Where all three
  converge, that is the evidence; where they diverge, pick and say why.
- `docs/BSENGINE_VS_UNITY_UNREAL.md` tracks feature parity and remaining gaps.
  **Verify its claims with `grep` before acting on them** — it is a stack of
  dated snapshots and its older prose is reliably out of date.
