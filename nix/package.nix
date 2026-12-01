{
  lib,
  stdenvNoCC,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  dpkg,
  makeBinaryWrapper,
  fontconfig,
  freetype,
  libxcb,
  libxkbcommon,
  vulkan-loader,
  wayland,
}:

let
  runtimeLibraries = [
    fontconfig
    freetype
    libxkbcommon
    vulkan-loader
    wayland
  ];
in
stdenvNoCC.mkDerivation (finalAttrs: {
  pname = "lente";
  # Pin a published release: Cargo.toml may already name an unreleased version.
  version = "0.1.0";

  src = fetchurl {
    url = "https://github.com/SigmaUno/lente/releases/download/v${finalAttrs.version}/Lente-${finalAttrs.version}-ubuntu-amd64.deb";
    hash = lib.fakeHash;
  };

  nativeBuildInputs = [
    autoPatchelfHook
    dpkg
    makeBinaryWrapper
  ];
  buildInputs = runtimeLibraries ++ [
    stdenv.cc.cc.lib
    libxcb
  ];
  runtimeDependencies = map lib.getLib runtimeLibraries;
  strictDeps = true;

  unpackPhase = ''
    runHook preUnpack
    dpkg-deb -x "$src" source
    runHook postUnpack
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p "$out"
    cp -a source/usr/. "$out/"

    substituteInPlace "$out/share/applications/io.github.sigmauno.Lente.desktop" \
      --replace-fail "Exec=lente" "Exec=$out/bin/lente" \
      --replace-fail "TryExec=lente" "TryExec=$out/bin/lente"
    runHook postInstall
  '';

  postFixup = ''
    wrapProgram "$out/bin/lente" \
      --prefix LD_LIBRARY_PATH : "/run/opengl-driver/lib:${lib.makeLibraryPath runtimeLibraries}"
  '';

  meta = {
    description = "Native GPU-rendered Kubernetes workbench";
    homepage = "https://github.com/SigmaUno/lente";
    license = lib.licenses.mit;
    platforms = [ "x86_64-linux" ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    mainProgram = "lente";
  };
})
