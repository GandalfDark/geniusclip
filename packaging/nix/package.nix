{
  lib,
  rustPlatform,
  importNpmLock,
  nodejs,
  pkg-config,
  wrapGAppsHook3,
  ffmpeg,
  glib-networking,
  gst_all_1,
  gtk3,
  libayatana-appindicator,
  libpulseaudio,
  webkitgtk_4_1,
  gpu-screen-recorder,
  src,
  version,
}:

let
  # Noise suppression has its model outside its crate's folder in the
  # repository, where vendoring leaves it behind.
  deepFilter = lib.findFirst (p: p.name == "deep_filter") null (fromTOML (builtins.readFile ../../Cargo.lock)).package;
  deepFilterSource = builtins.fetchGit {
    url = "https://github.com/Rikorose/DeepFilterNet";
    rev = lib.last (lib.splitString "#" deepFilter.source);
    allRefs = true;
  };
in
rustPlatform.buildRustPackage {
  pname = "geniusclip";
  inherit src version;

  cargoLock = {
    lockFile = ../../Cargo.lock;
    allowBuiltinFetchGit = true;
  };

  npmDeps = importNpmLock { npmRoot = ../..; };

  nativeBuildInputs = [
    importNpmLock.npmConfigHook
    nodejs
    pkg-config
    rustPlatform.bindgenHook
    wrapGAppsHook3
  ];

  buildInputs = [
    ffmpeg
    glib-networking
    gtk3
    libpulseaudio
    webkitgtk_4_1
  ]
  ++ (with gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-libav
  ]);

  # Whole-program LTO takes over 8 GB of memory; this comes close to it.
  env = {
    CARGO_PROFILE_RELEASE_LTO = "thin";
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16";
  };

  # The Windows build's FFmpeg folder and clang path.
  postPatch = ''
    rm -rf .cargo
    ln -s ${deepFilterSource}/models "$NIX_BUILD_TOP/cargo-vendor-dir/models"
  '';
  preBuild = "npm run build";

  cargoBuildFlags = [ "-p" "geniusclip" ];
  cargoTestFlags = [ "-p" "geniusclip" ];
  buildFeatures = [ "tauri/custom-protocol" ];

  installPhase = ''
    runHook preInstall
    sh packaging/linux/install.sh target/*/release/geniusclip $out
    runHook postInstall
  '';

  # The tray library is opened at run time; the recorder is a program of its
  # own. Its wrapper with the right to read the screen, which the NixOS
  # module sets up, comes first in PATH.
  preFixup = ''
    gappsWrapperArgs+=(
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath [ libayatana-appindicator ]}
      --suffix PATH : ${lib.makeBinPath [ gpu-screen-recorder ]}
    )
  '';

  passthru.recorder = gpu-screen-recorder;

  meta = {
    description = "Instant replay clip recorder: saves the last minutes of your game";
    homepage = "https://github.com/GandalfDark/geniusclip";
    license = lib.licenses.gpl3Plus;
    platforms = [ "x86_64-linux" ];
    mainProgram = "geniusclip";
  };
}
