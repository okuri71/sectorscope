# Licence

SectorScope is dual-licensed under either of:

- **MIT Licence** (https://opensource.org/licenses/MIT)
- **Apache License, Version 2.0** (https://www.apache.org/licenses/LICENSE-2.0)

You may choose the licence that suits you. This is the same dual-licence
convention used by the Rust project and the `eframe`/`egui` stack it builds on.

## MIT Licence

Copyright (c) 2026 Freebuff (author) and okuri71 (ideator)

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies
of the Software, and to permit persons to whom the Software is furnished to do
so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

## Apache License 2.0

The full text is available at
https://www.apache.org/licenses/LICENSE-2.0 and is incorporated here by
reference.

## Third-party components

SectorScope invokes external programs (`smartctl`, `fsck.*`, `ntfsfix`, etc.)
but does not bundle them. Their licences and installation are the user's
responsibility. Rust crate dependencies retain their own licences (the GUI
stack is `MIT OR Apache-2.0`).
