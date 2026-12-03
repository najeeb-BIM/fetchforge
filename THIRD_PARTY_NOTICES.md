# Third-party notices

Parts of the FetchForge engine are ported from or modelled on **Zing**
(https://github.com/dxniyvl/Zing), used under the MIT License below:

- `crates/engine/src/aes128.rs`: AES-128 tables and block decryption (ported).
- `crates/engine/src/segplan.rs`, `hls.rs`, `dash.rs`, `mediajobs.rs`, `tools.rs`:
  designs adapted from Zing (segment work stealing and checkpoints, HLS/DASH
  parsing and DRM detection, segment-level media resume, yt-dlp / ffmpeg
  supervision). The code was rewritten for FetchForge's blocking engine.
- Extension media detection (`extensions/*/background.js`): modelled on Zing's
  media sniffer.

```
MIT License

Copyright (c) 2026 dxniyvl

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
