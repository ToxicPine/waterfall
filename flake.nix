{
  description = "Waterfall, a GTK 4 desktop client for Skydive on Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    nix-appimage = {
      url = "github:pkgforge/nix-appimage/b6e7dfce75e9c37a3cc64af79ea4fa203f0192d9";
      flake = false;
    };
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    fenix,
    nix-appimage,
  }: let
    perSystem = nixpkgs.lib.genAttrs ["x86_64-linux" "aarch64-linux"] (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        toolchain = fenix.packages.${system}.stable.withComponents ["cargo" "clippy" "rustc" "rustfmt"];
        rustPlatform = pkgs.makeRustPlatform {
          cargo = toolchain;
          rustc = toolchain;
        };
        manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
        desktopSrc = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = ./src/desktop;
        };
        pot =
          pkgs.runCommand "waterfall.pot" {
            nativeBuildInputs = [pkgs.gettext];
          } ''
            cd ${desktopSrc}
            shopt -s globstar
            xgettext --language=Rust --from-code=UTF-8 --keyword= --keyword=tr \
              --add-comments=Translators --package-name=${manifest.name} \
              --package-version=${manifest.version} --no-wrap --no-git \
              -o "$out" src/desktop/**/*.rs
          '';
        sctp = pkgs.applyPatches {
          name = "waterfall-sctp-0.17.4";
          src = pkgs.fetchurl {
            name = "crate-webrtc-sctp-0.17.4.tar.gz";
            url = "https://static.crates.io/crates/webrtc-sctp/webrtc-sctp-0.17.4.crate";
            hash = "sha256-Y2Y+1XP2DvJubPnmzPDxNQ2roewOn8E/m1UhWc7sj5o=";
          };
          patches = [./patches/webrtc-sctp-reserve-stream-zero.patch];
        };
        runtimeTools = with pkgs; [grim wtype fuzzel pulseaudio];
        buildDeps = with pkgs; [gtk4 libadwaita libopus pipewire];
        testFonts = pkgs.makeFontsConf {
          fontDirectories = [pkgs.adwaita-fonts];
          includes = [
            (pkgs.writeText "waterfall-test-fonts.conf" ''
              <fontconfig>
                <alias><family>sans-serif</family><prefer><family>Adwaita Sans</family></prefer></alias>
                <alias><family>monospace</family><prefer><family>Adwaita Mono</family></prefer></alias>
              </fontconfig>
            '')
          ];
        };
        uiLibs = with pkgs; [
          libxkbcommon
          wayland
          libx11
          libxcb
          libxcursor
          libxi
          libxrandr
        ];
        gnomeExtension = pkgs.callPackage ./nix/gnome-extension.nix {};
        waterfall = rustPlatform.buildRustPackage waterfallAttrs;
        waterfallAttrs = {
          pname = manifest.name;
          inherit (manifest) version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./LICENSE
              ./build.rs
              ./po
              ./vendor/webrtc-sctp
              ./contrib
              ./packaging/share
              ./src
              ./examples
              ./schemas
              ./tests
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.nasm
            pkgs.pkg-config
            pkgs.gettext
            pkgs.wrapGAppsHook4
            pkgs.rustPlatform.bindgenHook
          ];
          buildInputs = buildDeps ++ uiLibs;
          FONTCONFIG_FILE = testFonts;
          preCheck = ''
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath [pkgs.wayland]}"
          '';
          postInstall = ''
            cp -r packaging/share "$out/"
            install -Dm644 LICENSE "$out/share/licenses/waterfall/LICENSE"
          '';
          preFixup = ''
            gappsWrapperArgs+=(
              --prefix PATH : "${pkgs.lib.makeBinPath runtimeTools}"
              --suffix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath uiLibs}"
            )
          '';
          meta = {
            description = manifest.description;
            homepage = manifest.repository;
            license = pkgs.lib.licenses.mit;
            mainProgram = "waterfall";
            platforms = pkgs.lib.platforms.linux;
          };
        };
        # Disallow service activation on the private test bus. Loading the
        # host session.conf can start a document portal and mount it in HOME.
        testBus = pkgs.writeText "waterfall-test-bus.conf" ''
          <busconfig>
            <type>session</type>
            <listen>unix:tmpdir=/tmp</listen>
            <auth>EXTERNAL</auth>
            <policy context="default">
              <allow send_destination="*" eavesdrop="true"/>
              <allow eavesdrop="true"/>
              <allow own="*"/>
            </policy>
          </busconfig>
        '';
        desktopTestTools = with pkgs; [
          bash
          coreutils
          dbus
          gawk
          glib.bin
          gnugrep
          gnused
          openbox
          xclip
          xdotool
          xprop
          xvfb-run
        ];
        checkedAppRun =
          pkgs.runCommand "AppRun" {
            nativeBuildInputs = [pkgs.shellcheck];
          } ''
            scripts=(${./nix/appimage/AppRun} ${./scripts}/*.sh)
            if grep -nE '^[[:space:]]*#[[:space:]]*shellcheck[[:space:]].*disable=' "''${scripts[@]}"; then
              echo "Remove inline ShellCheck suppressions" >&2
              exit 1
            fi
            shellcheck --norc --enable=all --severity=style --check-sourced --external-sources "''${scripts[@]}"
            install -m755 ${./nix/appimage/AppRun} "''${out:?}"
          '';
        devPackages =
          [
            pkgs.cmake
            pkgs.python3
            pkgs.alejandra
            pkgs.shellcheck
            toolchain
            pkgs.nasm
            pkgs.pkg-config
            pkgs.gettext
            pkgs.rustPlatform.bindgenHook
          ]
          ++ buildDeps
          ++ uiLibs
          ++ runtimeTools
          ++ desktopTestTools;
        shellHook = ''
          export WATERFALL_TEST_SCHEMA_DIR="${pkgs.gsettings-desktop-schemas}/share/gsettings-schemas/${pkgs.gsettings-desktop-schemas.name}/glib-2.0/schemas"
          export WATERFALL_TEST_FONTCONFIG_FILE="${testFonts}"
          export WATERFALL_TEST_DBUS_CONFIG="${testBus}"
          export WATERFALL_TEST_PATH="${pkgs.lib.makeBinPath desktopTestTools}"
          export LD_LIBRARY_PATH="''${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}${pkgs.lib.makeLibraryPath uiLibs}"
        '';
      in {
        # Plain Cargo and Nix consume the same checked-in, patched release.
        checks.sctp = pkgs.runCommand "check-waterfall-sctp" {} ''
          for item in Cargo.toml src examples LICENSE-APACHE LICENSE-MIT README.md; do
            diff -ru "${sctp}/$item" "${./vendor/webrtc-sctp}/$item"
          done
          touch "$out"
        '';
        checks.shellcheck = checkedAppRun;
        checks.waterfall = waterfall;
        checks.nixos-module = import ./nix/check-module.nix {
          inherit nixpkgs pkgs system;
          module = self.nixosModules.default;
        };
        checks.translations =
          pkgs.runCommand "check-waterfall-translations" {
            nativeBuildInputs = [pkgs.gettext];
          } ''
            for catalog in ${./po}/*.po; do
              msgfmt --check --statistics -o /dev/null "$catalog"
              msgcmp "$catalog" ${pot}
            done
            touch "$out"
          '';
        checks.desktop =
          pkgs.runCommand "check-waterfall-desktop" {
            nativeBuildInputs = [pkgs.desktop-file-utils pkgs.appstream];
            WATERFALL_TEST_BINARY = "${waterfall}/bin/waterfall";
            WATERFALL_TEST_PATH = pkgs.lib.makeBinPath desktopTestTools;
            WATERFALL_TEST_DBUS_CONFIG = testBus;
            FONTCONFIG_FILE = testFonts;
          } ''
            share=${waterfall}/share
            id=io.github.ToxicPine.Waterfall
            desktop-file-validate "$share/applications/$id.desktop"
            grep -Fxq "Icon=$id" "$share/applications/$id.desktop"
            test -s "$share/icons/hicolor/256x256/apps/$id.png"
            test -s "$share/icons/hicolor/scalable/apps/$id.svg"
            test -s "$share/icons/hicolor/scalable/apps/$id-symbolic.svg"
            appstreamcli validate --no-net "$share"/metainfo/*.metainfo.xml
            bash ${./scripts/test-desktop.sh}
            touch "$out"
          '';
        packages = {
          inherit waterfall pot;
          appimage = pkgs.callPackage ./nix/appimage {
            inherit checkedAppRun gnomeExtension;
            waterfall = rustPlatform.buildRustPackage (waterfallAttrs // {buildFeatures = ["appimage"];});
            runtime = pkgs.pkgsStatic.callPackage "${nix-appimage}/runtimes/appimage-type2-runtime" {};
            bubblewrap = pkgs.pkgsStatic.bubblewrap;
          };
          gnome-extension = gnomeExtension;
          default = waterfall;
          waterfall-rtc = waterfall // {meta = waterfall.meta // {mainProgram = "waterfall-rtc";};};
        };

        devShells.default = pkgs.mkShell {
          packages = devPackages;
          inherit shellHook;
        };
        formatter = pkgs.alejandra;
      }
    );
  in {
    packages = builtins.mapAttrs (_: outputs: outputs.packages) perSystem;
    checks = builtins.mapAttrs (_: outputs: outputs.checks) perSystem;
    devShells = builtins.mapAttrs (_: outputs: outputs.devShells) perSystem;
    formatter = builtins.mapAttrs (_: outputs: outputs.formatter) perSystem;

    nixosModules = {
      waterfall = import ./nix/module.nix {inherit (self) packages;};
      default = self.nixosModules.waterfall;
    };
  };
}
