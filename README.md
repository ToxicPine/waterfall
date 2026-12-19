# Waterfall

> [!WARNING]
> As of December 2026, [Skydive is unavailable on ChatGPT Pro in the EEA, UK, and Switzerland](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows).
> If you get `403 Forbidden` outside the US, connecting to a US VPN server may help.

Waterfall is an unofficial Linux desktop client for OpenAI Skydive. Ask it to
point something out, write a note on screen, or click and type in an app.
While sharing, Skydive can see and control your desktop.

![Waterfall on GNOME with Oranges circled and labeled Citrus in screen ink](docs/images/controls.png)

## Set up on GNOME

You need **GNOME on Wayland** and a ChatGPT account with Skydive access.
Choose one installation method. Both include the GNOME extension for
screen ink, global shortcuts and window placement.

### AppImage + GNOME extension

Check [Releases](https://github.com/ToxicPine/waterfall/releases) for the
`.AppImage` matching `uname -m` (`x86_64` or `aarch64`). If there’s no
release yet, use the Nix build command below. For a downloaded AppImage,
run these commands in the download folder.

```sh
chmod +x Waterfall-*.AppImage
./Waterfall-*.AppImage --install
```

This adds Waterfall to Activities and installs the app and extension for
your user. Without FUSE, use `APPIMAGE_EXTRACT_AND_RUN=1 ./Waterfall-*.AppImage --install` instead.

To build from source on Linux, run `nix build .#appimage` in the checkout,
then `./result/Waterfall-*.AppImage --install`.

### NixOS module

For a system-wide installation with the microphone off by default, add
Waterfall to your flake’s inputs.

```nix
inputs.waterfall.url = "github:ToxicPine/waterfall";
```

Add `waterfall` to the arguments of `outputs` and append these two entries
to your host’s `modules` list.

```nix
waterfall.nixosModules.default
{
  programs.waterfall = {
    enable = true;
    settings.mic = false;
    gnomeExtension = {
      enable = true;
      enableByDefault = true;
    };
  };
}
```

## Try screen ink

If the extension isn’t active, log out and back in, then enable
**Waterfall Click-Through Overlay** in Extensions. Open **Waterfall**
from Activities.

1. Waterfall can use your existing Codex ChatGPT login. Otherwise, choose
   **Sign In with ChatGPT**. Check the microphone toggle before sharing.
2. In Text Editor, type *Apples*, *Oranges*, and *Pears* on separate lines.
   When the controls show **Ready**, click ▶ or press **Super+Shift+G**.
3. In GNOME’s Remote Desktop dialog, select your display, turn on **Allow
   Remote Interaction**, and click **Share**. If you see **No Access**, click
   the retry arrow and check that switch.

   <img src="docs/images/remote-desktop.png" alt="GNOME Remote Desktop with Allow Remote Interaction enabled" width="420">

4. Wait for **Sharing**, then press **Super+Shift+K**. Paste this request
   into the prompt at the bottom right and press **Enter**.

   > Circle Oranges in red and label it Citrus using screen ink.

   ![The prompt in Waterfall’s command editor](docs/images/command.png)

5. Click the red stop button or press **Super+Shift+G** to end sharing.
   **×** only hides the controls. **Super+Shift+F** brings them back.

## Controls and preferences

- **Super+Shift+X** immediately stops sharing.
- The prompt opens only while sharing. **Ctrl+L** also opens it when
  Waterfall has focus. **Shift+Enter** adds a line. If sharing ends with a
  draft, click **Copy prompt** in the notification to keep it.
- Ink sits over your apps. Use **Preferences → General → Clear Overlay**
  to remove it without stopping the session.
- In **General**, enable **Animate Ink Text** to reveal short phrases.
  For larger text, set **Ink Text Scale** to `125` and reconnect.
- For voice input, enable **Audio → Microphone on Connect**.

Preferences saves your overrides in `~/.config/waterfall/config.toml`.
For connection issues, run `waterfall --probe` or see the
[NixOS guide](docs/nixos.md).

## License

Waterfall is a fork of [Freefall](https://github.com/colonelpanic8/freefall)
by Ivan Malison. Both projects use the [MIT License](LICENSE).
