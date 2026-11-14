{
  lib,
  rustPlatform,
  pkg-config,
  pipewire,
}:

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
    rustPlatform.bindgenHook
  ];
  buildInputs = [ pipewire ];

  meta = {
    description = "Use an iPhone as a PipeWire microphone over USB";
    mainProgram = "iphone-mic";
    platforms = lib.platforms.linux;
  };
}
