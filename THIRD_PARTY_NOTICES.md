# Third-party notices

This project builds on the work of others. FlatOut 2 itself belongs to its rights holders and is not covered by this project's license.

- **NFSU2 recompiled port** (https://github.com/manuelpllull/nfsu2-recompiled-r36s): the runtime and part of the scripts come from it. Its code is released under the MIT License.
- **MojoShader** (`third_party/mojoshader`, zlib license, see its `LICENSE.txt`), distributed unmodified.
- **stb** (`third_party/stb`), public domain or MIT.
- **SDL2, EGL, OpenGL ES and other headers** in `runtime/sdk`, under their own licenses.
- **The on-device build kit** (`fo2kit.squashfs`, made by `kit/build_devkit.sh`): clang and lld 18 (apt.llvm.org), glibc, libgcc and libstdc++ from Debian bullseye, Cranelift and the other Rust crates compiled into `fo2recomp`, and Capstone. Their license texts are in the port's `flatout2/licenses/` and in the kit's own `licenses/`.
- **pcrecomp** (https://github.com/sp00nznet/pcrecomp) is used to build the port. Its license:

```
MIT License

Copyright (c) 2026 sp00nz

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
