{
  lib,
  stdenvNoCC,
}: let
  src = ../contrib/gnome-extension;
  metadata = builtins.fromJSON (builtins.readFile (src + "/metadata.json"));
in
  stdenvNoCC.mkDerivation {
    pname = "gnome-shell-extension-waterfall";
    version = toString metadata.version;
    inherit src;
    dontBuild = true;

    installPhase = ''
      runHook preInstall
      install -Dm644 -t "$out/share/gnome-shell/extensions/${metadata.uuid}" \
        metadata.json extension.js
      install -Dm644 ${../LICENSE} "$out/share/licenses/gnome-shell-extension-waterfall/LICENSE"
      runHook postInstall
    '';

    passthru.extensionUuid = metadata.uuid;
    meta = {
      inherit (metadata) description;
      homepage = metadata.url;
      license = lib.licenses.mit;
      platforms = lib.platforms.linux;
    };
  }
