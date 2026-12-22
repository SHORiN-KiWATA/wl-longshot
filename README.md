# wl-longshot

## [ENGLISH](README.md)

A scrolling screenshot tool for Wayland compositors.

![](./pics/showcase.gif)

## Installation

- Arch Linux

    ```
    yay -S wl-longshot-git
    ```

    Then you can simply run `wl-longshot`.

## Usage

Run `wl-longshot` in a terminal, select a region, scroll, and press Enter to finish. The picture is saved to `~/Pictures/Screenshots/longshots` and copied to the clipboard.

`wl-longshot-menu` does the same with a menu (`fuzzel`, `rofi` or `wofi`), so it can be bound to a key.

While capturing, a preview next to the region shows the result so far. Click it to zoom, scroll it with the wheel, and drag its upper or lower line to crop the picture.

- You may scroll up and down; every part is added where it belongs.
- Two frames in a row have to overlap. If you scrolled too fast, a part is left out rather than guessed: scroll back to where the preview ends and go on from there.
- Text on a translucent or blurred background works. The background itself does not scroll, so it shows seams.
- Lines that look all the same, such as logs on a translucent terminal, should not be scrolled by whole pages.

Requirements: a compositor with `wlr-screencopy`, `slurp` and `wl-clipboard`. Optional: `grim` (for `--backend grim`), `satty` (for `--edit`), `xdg-utils` (for `--open`).

See `wl-longshot --help` for all options. `--debug-dir <dir>` saves the captured frames and a log of how they were stitched, which helps with bug reports.

## Sponsor 赞助

If this project helps you, consider buying me a coffee ☕

如果这个项目帮到了你，欢迎请我喝杯咖啡 ☕ 你的支持会让它持续更新下去。

<img src="https://raw.githubusercontent.com/SHORiN-KiWATA/.github/main/images/wechat.jpg" width="200" alt="微信赞赏码"> <img src="https://raw.githubusercontent.com/SHORiN-KiWATA/.github/main/images/alipay.png" width="134" alt="支付宝收款码">

手机上看可以打开 [赞助页](https://github.com/SHORiN-KiWATA/.github/blob/main/SPONSOR.md)，支付宝能直接点链接付款。

## Thanks

- [snemc](https://github.com/jswysnemc): Provided the inspiration for the screen recording-based scrolling screenshot implementation.
- [SHORiN-KiWATA](https://github.com/SHORiN-KiWATA): Designed the specific implementation methods and features.
- [Google Gemini](https://gemini.google.com/): Completed the main logic and core code.