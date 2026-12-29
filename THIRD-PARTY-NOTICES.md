# Third-party notices

RustyShell is an independent implementation written in Rust. It is not made,
endorsed or supported by Microsoft. "PowerShell" is a trademark of Microsoft
Corporation and is used here only to describe compatibility.

## PowerShell

The PowerShell source code (https://github.com/PowerShell/PowerShell) served as
the reference for the behaviour of the language and its commands. No code of it
is part of this repository. These items are derived from PowerShell:

- `crates/core/data/*.tsv`: names, parameter sets, parameter types and aliases of
  the commands, dynamic parameters, help link ids, confirmation levels, enum
  values, type names and base types, exported from an installed copy of
  PowerShell 7.
- `tests/golden/*.txt`: recorded output of PowerShell 7 for test scripts.
- The wording of error messages, which scripts may depend on.

PowerShell is distributed under this licence:

> Copyright (c) Microsoft Corporation.
>
> MIT License
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all
> copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

## Rust crates

The program links Rust crates from crates.io under permissive licences.
`cargo tree` lists them; `cargo install cargo-license && cargo license` shows
the licence of each.

## mimalloc

The memory allocator mimalloc (https://github.com/microsoft/mimalloc) is linked
through the crate `libmimalloc-sys`. It is distributed under the MIT License,
whose text is given above:

> Copyright (c) 2018-2025 Microsoft Corporation, Daan Leijen
