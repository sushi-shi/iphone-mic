{
  description = "iphone-mic: use an iPhone (SE 1st gen) as a Linux microphone over USB, analog jack, or Bluetooth";

  # Same nixpkgs rev as the sibling project flakes so they share one closure.
  # rust-overlay supplies the aarch64-apple-ios standard library, which
  # nixpkgs' rustc does not ship.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/1559d3daa3ecc813a650b79375ea61b6741b8746";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      # What the camera needs: core, app/convert/text elements, and the H.264 decoder.
      gstPlugins =
        pkgs: with pkgs.gst_all_1; [
          gstreamer
          gst-plugins-base
          gst-libav
        ];
      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          # Build the daemon with rust-overlay's current stable, not nixpkgs'
          # rustc, so the gstreamer crates' MSRV (kstring needs 1.96+) doesn't
          # tie the build to whatever rust the host system's nixpkgs ships.
          rustPlatform =
            pkgs.makeRustPlatform {
              cargo = pkgs.rust-bin.stable.latest.minimal;
              rustc = pkgs.rust-bin.stable.latest.minimal;
            }
            // {
              inherit (pkgs.rustPlatform) bindgenHook;
            };
        in
        rec {
          iphone-mic-daemon = pkgs.callPackage ./nix/daemon.nix { inherit rustPlatform; };
          plumesign = pkgs.callPackage ./nix/plumesign.nix { };
          default = iphone-mic-daemon;
        }
      );

      nixosModules.default = import ./nix/module.nix self;

      checks = forAllSystems (system: {
        camera = import ./nix/test.nix {
          pkgs = pkgsFor system;
          inherit self;
        };
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          rust = pkgs.rust-bin.stable.latest.default.override {
            targets = [ "aarch64-apple-ios" ];
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rust
              pkg-config
              pipewire # libpipewire for the daemon
              rustPlatform.bindgenHook # libclang + libc headers for pipewire-sys
              gst_all_1.gstreamer.dev # headers and pkg-config for the camera
              gst_all_1.gst-plugins-base.dev
              # iOS: linked by rust-lld (ships with the toolchain) against an
              # iPhoneOS.sdk from Xcode, which nixpkgs can't ship; see README.
              xar
              pbzx
              cpio
              rcodesign
              # Device side: usbmuxd tunnel, install, logs.
              libimobiledevice
              usbmuxd
              self.packages.${system}.plumesign # sign + install with an Apple ID
              # Bundle / inspect.
              zip
              unzip
              file
              python3
              just
              nixfmt
            ];

            # rust-lld drives ld64 directly; rustc passes -arch/-platform_version
            # and -syslibroot from SDKROOT. Keep in sync with Info.plist.
            CARGO_TARGET_AARCH64_APPLE_IOS_LINKER = "rust-lld";
            IPHONEOS_DEPLOYMENT_TARGET = "15.0";
            RUST_BACKTRACE = "1";
            # -ugly only for fake-phone, which has to encode.
            GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" (
              gstPlugins pkgs ++ [ pkgs.gst_all_1.gst-plugins-ugly ]
            );

            shellHook = ''
              export IPHONE_MIC_ROOT=$PWD
              echo "iphone-mic"
              echo "  daemon:     cargo run -p iphone-mic-daemon"
              echo "  fake phone: cargo run -p iphone-mic-daemon --bin fake-phone"
              echo "  ios app:    just ipa   (needs IOS_SDK=/path/to/iPhoneOS.sdk)"
            '';
          };
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt);
    };
}
