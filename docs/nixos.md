# Waterfall on NixOS

Add this input to your flake and include `waterfall` in the arguments to
`outputs`.

```nix
inputs.waterfall.url = "github:ToxicPine/waterfall";
```

Include the module in your host’s `nixosSystem` modules list.

```nix
modules = [
  waterfall.nixosModules.default
  {
    programs.waterfall = {
      enable = true;
      settings = {
        command_corner = "bottom-right";
        command_shortcut = "super-shift-k";
        mic = false;
      };
      gnomeExtension = {
        enable = true;
        enableByDefault = true;
      };
    };
  }
];
```

The module installs Waterfall for all users. Each user signs in separately.
Keep credentials and private instructions out of Nix. Other local users can
read the Nix store.

## Updates and tray

- **NixOS module** — Update Waterfall through your flake.
- **Installed AppImage** — In **Preferences → General → Application**, choose
  **Check for Updates**, then **Download Update**. End sharing before choosing
  **Restart & Update**. Quitting instead discards the download. Waterfall keeps
  the previous version at `~/.local/bin/waterfall.previous`.
- **Portable AppImage** — Choose **Open Latest Release** to download a new copy.

Waterfall checks GitHub only when you ask. On GNOME, the optional AppIndicator
extension puts **Show Controls**, **Quit Waterfall** and any AppImage update
actions in the top bar. You can use all of them without a tray.

## GNOME Shell

Both extension options default to false. The extension provides global
shortcuts, window placement and click-through ink. After installing,
log out and back in. `enableByDefault` supplies an unlocked dconf default.
If you already manage enabled extensions, add `waterfall@toxicpine.github.io`
to your list or enable Waterfall in Extensions. Check for a per-user copy
shadowing the system version with
`gnome-extensions info waterfall@toxicpine.github.io`.

| Action | In Waterfall | GNOME shortcut |
| --- | --- | --- |
| Connect or stop | Ctrl+Shift+Space | Super+Shift+G |
| Force Stop | Esc twice | Super+Shift+X |
| Mute or unmute | Ctrl+M | Super+Shift+M |
| Type a command while sharing | Ctrl+L | Super+Shift+K by default |
| Preferences | Ctrl+, | Super+Shift+, |
| Show controls | Ctrl+H | Super+Shift+F |

The controls open at the top center of the current monitor. Drag them where
you want them. They follow you between workspaces and keep their position.
**Ctrl+W** hides them on every workspace without stopping sharing.

When the controls show **Sharing**, open the command editor and press Enter
to send a request. Shift+Enter inserts a newline. Ctrl+W in the editor keeps
your draft for this session. If sharing ends first, choose **Copy prompt**
in the notification. Only the latest unsent prompt is held in memory.
Changing accounts or quitting clears it.

On Wayland, ink replies appear in short phrases by default. Turn off
**Preferences → General → Animate Ink Text** or set `typewriter = false`
in TOML to show full replies at once. Turning it off mid-reply reveals the
rest immediately. Pen strokes always appear at once.

**Preferences → General → Ink Text Scale** adjusts Skydive’s on-screen
text after reconnecting. The default is 100%. Set `ink_text_scale = 125`
for 25% larger text. Values from 50 to 200 apply to both requested sizes
and the fallback size. Pen widths stay the same.

### Model speed

If you know the model ID for a speed offered to your account, enter it in
**Preferences → Agent → Model ID** and reconnect. Clear the field or set `model = ""` in TOML to
restore the service default. Waterfall doesn’t fetch the [speed options](protocol.md#connection)
for your account. **Reasoning Effort** is a separate setting.

## Sign-in and desktop access

Codex is optional. The default profile checks for a launch token, a saved
Waterfall sign-in, then an existing Codex ChatGPT sign-in. Waterfall can
read Codex credentials without the CLI. If the file is missing or unreadable
and Codex is installed, Waterfall also checks its app-server. Waterfall
refreshes its own saved sign-in when connecting and leaves Codex credentials
untouched. Named profiles use their own Waterfall sign-in.

If Waterfall cannot check the account, it stops sharing and retries the
check every 15 seconds. Recovery never starts sharing automatically.
If there is no usable login, choose **Sign In with ChatGPT** or run
`waterfall --login`. Neither option requires Codex.

**Open Browser** returns to `http://localhost:1455/auth/callback` after
approval. For a remote desktop or VM, choose **Use a Device Code** and
approve the code in a trusted browser.
Keep the code private. Cancel closes the chooser. Esc stops pending sign-in.

**Ready** means desktop capabilities were detected. Connecting can still
prompt for approval. GNOME Wayland requires the ScreenCast and RemoteDesktop
portals with pointer and keyboard access. Turn on **Allow Remote Interaction**
before clicking **Share**. X11 requires XTEST. **No Access**
blocks shortcuts, wake words and external starts. Restore access and retry
from the pill.

**Preferences → Activity → Run Diagnostics** or `waterfall --probe` checks
services and account access without sharing the screen. A successful check
does not guarantee the service will accept a session. HTTP 403 alone does
not invalidate your sign-in.

## Configuration

The module validates nonempty `settings` with `waterfall --check-config` and
installs them in `/etc/xdg/waterfall/config.toml`. Waterfall reads the first
matching file in `XDG_CONFIG_DIRS`. Personal preferences in
`$XDG_CONFIG_HOME/waterfall/config.toml` override individual defaults.
Preferences writes these personal overrides and leaves system defaults intact.
An explicit `--config FILE` directs both reads and writes to that file instead.
Saving rewrites the TOML, so comments and formatting can change.
Check a personal file offline with `waterfall --check-config ~/.config/waterfall/config.toml`.

Restart Waterfall after changing configuration files or launch variables.
Reconnecting checks live devices and saved accounts again. Only the desktop
preferences can grant [external access](control.md).

## Optional wake detection

Supply a compatible streaming Zipformer2 model and matching SentencePiece
Unigram tokenizer. Waterfall never downloads or searches for models.

```nix
environment.sessionVariables = {
  WATERFALL_WAKE_ENCODER = "/path/to/encoder.onnx";
  WATERFALL_WAKE_DECODER = "/path/to/decoder.onnx";
  WATERFALL_WAKE_JOINER = "/path/to/joiner.onnx";
  WATERFALL_WAKE_TOKENIZER = "/path/to/tokenizer.model";
};
```

The spotter expects 16 kHz mono audio, 45 frames of 80 mel features per
encoder call, a 32-frame step and a two-token decoder context. Log out and
back in, then enable **Preferences → Audio → Wake Words → Listen Locally**
or set `programs.waterfall.settings.wake_word.enabled = true;`. Paths alone
never start the microphone. Run Diagnostics identifies missing assets.
Manual controls remain available if the model fails to load.
