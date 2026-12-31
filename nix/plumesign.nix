# plumesign (from Impactor): signs and installs the IPA with a free Apple ID.
# Not in nixpkgs, so this wraps the upstream release binary. It only links
# glibc and libgcc, so autoPatchelf is enough.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
}:
let
  version = "2.7.3";
  sources = {
    x86_64-linux = {
      arch = "x86_64";
      hash = "sha256-19Yx0E/YC/E0/vmnxx9wTprpLz2PfkiV8Q3kI2rNwXc=";
    };
    aarch64-linux = {
      arch = "aarch64";
      hash = "sha256-YuYuqV8zbRRalgpmFiVs80x+gPj8uRdRoF3/U+JIXYg=";
    };
  };
  src = sources.${stdenv.hostPlatform.system};
in
stdenv.mkDerivation {
  pname = "plumesign";
  inherit version;

  src = fetchurl {
    url = "https://github.com/khcrysalis/Impactor/releases/download/v${version}/plumesign-linux-${src.arch}";
    inherit (src) hash;
  };

  dontUnpack = true;
  nativeBuildInputs = [ autoPatchelfHook ];
  buildInputs = [ stdenv.cc.cc.lib ];

  installPhase = ''
    runHook preInstall
    install -Dm755 $src $out/bin/plumesign
    runHook postInstall
  '';

  meta = {
    description = "Sign and sideload iOS apps with an Apple ID (from Impactor)";
    homepage = "https://github.com/khcrysalis/Impactor";
    license = lib.licenses.mit;
    platforms = builtins.attrNames sources;
    mainProgram = "plumesign";
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
