# Adapted from ToxicPine/preform-linux and pkgforge/nix-appimage (MIT, see LICENSE).
{
  lib,
  stdenvNoCC,
  runCommand,
  closureInfo,
  squashfsTools,
  checkedAppRun,
  python3,
  zsync,
  zsync2,
  runtime,
  bubblewrap,
  gnomeExtension,
  waterfall,
}: let
  arch = stdenvNoCC.hostPlatform.parsed.cpu.name;
  desktopId = "io.github.ToxicPine.Waterfall";
  filename = "Waterfall-${waterfall.version}-${arch}.AppImage";
  repo = lib.removePrefix "https://github.com/" waterfall.meta.homepage;
  updateInformation = "gh-releases-zsync|${lib.replaceStrings ["/"] ["|"] repo}|latest|Waterfall-*-${arch}.AppImage.zsync";
  downloadUrl = "${waterfall.meta.homepage}/releases/download/v${waterfall.version}/${filename}";
  closure = closureInfo {rootPaths = [waterfall zsync2];};
in
  runCommand filename {
    nativeBuildInputs = [
      squashfsTools
      zsync
      (python3.withPackages (p: [p.pyelftools]))
    ];
    passthru = {inherit updateInformation downloadUrl;};
  } ''
    test -x ${lib.getExe waterfall}
    python ${./update-info.py} ${runtime} runtime ${lib.escapeShellArg updateInformation}

    mkdir -p "''${out:?}" appdir
    install -m755 ${checkedAppRun} appdir/AppRun
    install -m755 ${bubblewrap}/bin/bwrap appdir/bwrap
    install -m644 ${./LICENSE} appdir/LICENSE
    install -m644 ${waterfall}/share/applications/${desktopId}.desktop appdir/
    install -m644 ${waterfall}/share/icons/hicolor/256x256/apps/${desktopId}.png appdir/
    install -m644 ${waterfall}/share/icons/hicolor/scalable/apps/${desktopId}.svg appdir/
    install -m644 ${waterfall}/share/icons/hicolor/scalable/apps/${desktopId}-symbolic.svg appdir/
    install -Dm644 -t "appdir/extensions/${gnomeExtension.extensionUuid}" \
      ${gnomeExtension}/share/gnome-shell/extensions/"${gnomeExtension.extensionUuid}"/* \
      ${gnomeExtension}/share/licenses/gnome-shell-extension-waterfall/LICENSE
    ln -s ${lib.getExe waterfall} appdir/entrypoint
    ln -s ${lib.getExe zsync2} appdir/zsync2
    ln -s ${desktopId}.png appdir/.DirIcon

    # Keep absolute /nix/store paths, then add the AppDir at the image root.
    mapfile -t store_paths < ${closure}/store-paths
    image="''${out}/${filename}"
    offset=$(stat -c%s runtime)
    unset SOURCE_DATE_EPOCH
    args=(
      -offset "''${offset}" -all-root -no-xattrs
      -mkfs-time 1 -all-time 1 -b 1M -comp zstd -Xcompression-level 15
      -processors "''${NIX_BUILD_CORES:?}" -no-progress -quiet
    )
    mksquashfs "''${store_paths[@]}" "''${image}" -no-strip -noappend "''${args[@]}"
    mksquashfs appdir "''${image}" -no-recovery "''${args[@]}"
    dd if=runtime of="''${image}" conv=notrunc status=none
    chmod 755 "''${image}"
    touch -d @1 "''${image}"
    zsyncmake -u ${lib.escapeShellArg downloadUrl} -o "''${image}.zsync" "''${image}"
    cd "''${out}" || exit 1
    sha256sum ${filename} ${filename}.zsync > SHA256SUMS
  ''
