{
  nixpkgs,
  pkgs,
  system,
  module,
}: let
  evaluate = options:
    (nixpkgs.lib.nixosSystem {
      inherit system;
      modules = [
        module
        {
          system.stateVersion = "25.11";
          programs.waterfall = options;
        }
      ];
    }).config;
  minimal = evaluate {enable = true;};
  configured = evaluate {
    enable = true;
    settings = {
      command_corner = "top-left";
      command_shortcut = "super-shift-return";
      mic = false;
      fps = 15;
      wake_word.chimes = false;
      reasoning_effort = "xlow";
    };
    gnomeExtension = {
      enable = true;
      enableByDefault = true;
    };
  };
  cfg = configured.programs.waterfall;
  extension = cfg.gnomeExtension.package;
  enabled =
    builtins.any (
      db: builtins.elem extension.extensionUuid (db.settings."org/gnome/shell".enabled-extensions or [])
    )
    configured.programs.dconf.profiles.user.databases;
  settings = configured.environment.etc."xdg/waterfall/config.toml".source;
in
  assert builtins.elem cfg.package minimal.environment.systemPackages;
  assert !(builtins.elem extension minimal.environment.systemPackages);
  assert !(minimal.environment.etc ? "xdg/waterfall/config.toml");
  assert builtins.elem extension configured.environment.systemPackages;
  assert enabled;
    pkgs.runCommand "check-waterfall-nixos-module" {} ''
      dir="${extension}/share/gnome-shell/extensions/${extension.extensionUuid}"
      test -s "$dir/extension.js"
      test -s "$dir/metadata.json"
      ${pkgs.lib.getExe cfg.package} --check-config ${settings}
      for setting in 'fps = 99' 'wake_word.chime = false' 'hyprland_bindings = true'; do
        echo "$setting" > invalid.toml
        if ${pkgs.lib.getExe cfg.package} --check-config invalid.toml; then
          echo "Invalid setting was accepted: $setting" >&2
          exit 1
        fi
      done
      touch "$out"
    ''
