{packages}: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.programs.waterfall;
  local = packages.${pkgs.stdenv.hostPlatform.system};
  pkgsText = "inputs.waterfall.packages.${pkgs.stdenv.hostPlatform.system}";
  toml = pkgs.formats.toml {};
  settingsFile = toml.generate "waterfall.toml" cfg.settings;
in {
  options.programs.waterfall = {
    enable = lib.mkEnableOption "Waterfall, a GTK desktop client for Skydive";
    package = lib.mkPackageOption local "waterfall" {inherit pkgsText;};

    settings = lib.mkOption {
      type = toml.type;
      default = {};
      example = lib.literalExpression ''
        {
          command_corner = "bottom-right";
          command_shortcut = "super-shift-k";
          mic = false;
          fps = 15;
        }
      '';
      description = ''
        System defaults in Waterfall's config.toml format. Per-user settings
        override these defaults. An explicit --config bypasses them.
        The Nix store is public. Keep credentials and private instructions
        out of this option. Authentication remains per user.
      '';
    };

    gnomeExtension = {
      enable = lib.mkEnableOption "system-wide installation of Waterfall's GNOME Shell extension";
      package = lib.mkPackageOption local "gnome-extension" {inherit pkgsText;};
      enableByDefault = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Supply an unlocked GNOME Shell enabled-extensions default through dconf.
          Existing user lists and earlier system defaults take precedence.
          Users with a custom list can enable Waterfall in Extensions.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.gnomeExtension.enableByDefault -> cfg.gnomeExtension.enable;
        message = "programs.waterfall.gnomeExtension.enableByDefault requires gnomeExtension.enable.";
      }
    ];

    environment.systemPackages =
      [cfg.package]
      ++ lib.optional cfg.gnomeExtension.enable cfg.gnomeExtension.package;

    environment.etc."xdg/waterfall/config.toml" = lib.mkIf (cfg.settings != {}) {
      source = pkgs.runCommand "waterfall-config.toml" {} ''
        ${lib.getExe cfg.package} --check-config ${settingsFile}
        cp ${settingsFile} "$out"
      '';
    };

    programs.dconf = lib.mkIf cfg.gnomeExtension.enableByDefault {
      enable = true;
      profiles.user.databases = lib.mkAfter [
        {
          settings."org/gnome/shell".enabled-extensions = [
            cfg.gnomeExtension.package.extensionUuid
          ];
        }
      ];
    };
  };
}
