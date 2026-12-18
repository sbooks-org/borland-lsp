# borland-lsp

A language server for 16-bit DOS projects that mix Borland C and Turbo Assembler. Follow a C call to a TASM `PUBLIC` procedure, find uses of a C variable declared `EXTRN` in assembly, or jump to a procedure-local `@@` label without landing in another procedure.

The Rust server understands IDEAL and MASM-style declarations, conditional includes, segmented pointers, calling conventions, and Borland `#if` expressions involving enums and `sizeof`. It uses `clangd` for general C support and `asm-lsp` for x86 instruction help. Both must be on the server's `PATH` even if you only open one language.

## Install

Use a Rust toolchain with edition 2024 support. On macOS with Homebrew and Apple's Command Line Tools:

```sh
brew install rust asm-lsp
command -v clangd
git clone https://github.com/sbooks-org/borland-lsp.git
cd borland-lsp
cargo install --locked --path .
```

If `clangd` is missing, install LLVM and add its `bin` directory to `PATH`. Make sure your editor can also find Cargo's install directory (normally `~/.cargo/bin`).

## Configure a project

Start `borland-lsp` without arguments over stdio, with the project root as the working directory and LSP `rootUri`. Route both languages through this server rather than starting separate clients for its backends.

Put this `.asm-lsp.toml` at the project root to select x86 even on an ARM host and avoid host assembler diagnostics:

```toml
[default_config]
assembler = "masm"
instruction_set = "x86"

[default_config.opts]
diagnostics = false
default_diagnostics = false
```

For example, an Oh My Pi client can use this `.omp/lsp.json`:

```json
{
  "servers": {
    "clangd": { "disabled": true },
    "borland-lsp": {
      "command": "borland-lsp",
      "rootMarkers": [".asm-lsp.toml"],
      "fileTypes": [".c", ".h", ".asm", ".equ", ".asi", ".inc"],
      "initOptions": {
        "source": "SOURCE",
        "memoryModel": "medium",
        "target": "ega",
        "includePaths": [],
        "defines": []
      }
    }
  }
}
```

Other clients can pass the `initOptions` object as LSP `initializationOptions`. The example shows the defaults.

- `source` is a single directory of C, header, and assembly files. Extensions are case-insensitive. Use `.` for files at the project root.
- `includePaths` lists additional C header directories relative to the root, for example `["BORLANDC/INCLUDE"]`. Supply your own SDK headers; the server does not bundle them.
- `memoryModel` accepts `tiny`, `small`, `medium`, `compact`, `large`, or `huge`. In medium model, ordinary data pointers occupy two bytes and function pointers occupy four.
- `defines` accepts names or assignments such as `["DEBUG", "LEVEL=2"]`. The `target` presets reflect Foray in the Forest: `ega` and `ega286` add nothing, `cga` adds `FITFCGA`, and `mcga` and `plasma` additionally define `FITFMCGA` or `FITFMONO`, respectively.
- `forcedIncludes` maps a file to its owning header or translation unit for native analysis, for example `{"DEVICE.H":"SYSTEM.H"}`. For fragments that need closing tokens when opened alone, `clangdSuffixes` maps filenames to text appended only in clangd's view.

The server adapts Borland syntax in memory, not on disk. If you supply a compilation database, configure clangd to parse uppercase `.C` files as C (`-x c`) and mirror your build defines and include paths. Clangd uses a 32-bit approximation, not a DOS compiler. Use BCC and TASM to validate the build.

## Test

```sh
cargo test --locked
```

The integration tests launch both backends in temporary workspaces. All test inputs are embedded in the Rust tests; no game source, DOS SDK, or emulator is required.

## Licence

[MIT No Attribution (MIT-0)](LICENCE) covers the server and original test fixtures. Dependencies retain their own licences. If you distribute binaries, include the notices required by the dependencies you ship.
