{
  lib,
  rustPlatform,
  pkg-config,
  makeWrapper,
  pipewire,
  gst_all_1,
}:
let
  # Core, app/convert/text elements, and the H.264 decoder.
  gstPlugins = lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" [
    gst_all_1.gstreamer
    gst_all_1.gst-plugins-base
    gst_all_1.gst-libav
  ];
in
rustPlatform.buildRustPackage {
  pname = "iphone-mic-daemon";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      ../daemon
      ../ios # workspace member; not built here, but cargo needs its manifest
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "iphone-mic-daemon"
  ];
  cargoTestFlags = [
    "-p"
    "iphone-mic-daemon"
    "-p"
    "iphone-mic-protocol"
  ];

  nativeBuildInputs = [
    pkg-config
    makeWrapper
    rustPlatform.bindgenHook
  ];
  buildInputs = [
    pipewire
    gst_all_1.gstreamer
    gst_all_1.gst-plugins-base
  ];

  # No fonts in the build sandbox to draw the status cards with.
  checkFlags = [ "--skip=camera::card::tests::draws_text" ];

  postInstall = ''
    for bin in iphone-mic fake-phone; do
      wrapProgram "$out/bin/$bin" --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${gstPlugins}
    done
  '';

  meta = {
    description = "Use an iPhone as a PipeWire microphone and a webcam over USB";
    mainProgram = "iphone-mic";
    platforms = lib.platforms.linux;
  };
}
