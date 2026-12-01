{
  runCommand,
  desktop-file-utils,
  glibc,
  lente,
}:

runCommand "lente-nix-runtime-check"
  {
    nativeBuildInputs = [
      desktop-file-utils
    ];
  }
  ''
    ${glibc.bin}/bin/ldd ${lente}/bin/.lente-wrapped > dependencies.txt
    if grep -q 'not found' dependencies.txt; then
      cat dependencies.txt
      exit 1
    fi

    desktop-file-validate ${lente}/share/applications/io.github.sigmauno.Lente.desktop
    test -s ${lente}/share/icons/hicolor/scalable/apps/io.github.sigmauno.Lente.svg
    test -s ${lente}/share/doc/lente/LICENSE
    touch "$out"
  ''
