# NixOS module: `imports = [ iphone-mic.nixosModules.default ];` then
#   services.iphone-mic.enable = true;
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.iphone-mic;
  system = pkgs.stdenv.hostPlatform.system;

  # `~/x` becomes "$HOME"/'x' in the script; anything else is quoted as is.
  ipa =
    if lib.hasPrefix "~/" cfg.renew.ipa then
      ''"$HOME"/${lib.escapeShellArg (lib.removePrefix "~/" cfg.renew.ipa)}''
    else
      lib.escapeShellArg cfg.renew.ipa;

  # Free Apple ID signatures last 7 days. Renew once the last renewal is
  # older than `renew.afterDays`, whenever the phone happens to be plugged in.
  renewScript = pkgs.writeShellApplication {
    name = "iphone-mic-renew";
    runtimeInputs = [
      cfg.renew.plumesign
      pkgs.python3
      pkgs.coreutils
    ];
    text = ''
      stamp="''${XDG_STATE_HOME:-$HOME/.local/state}/iphone-mic/renewed"
      ipa=${ipa}
      if [ -f "$stamp" ]; then
        age=$(( $(date +%s) - $(stat -c %Y "$stamp") ))
        if [ "$age" -lt ${toString (cfg.renew.afterDays * 86400)} ]; then
          exit 0 # renewed recently
        fi
      fi
      if [ ! -f "$ipa" ]; then
        echo "no IPA at $ipa: run 'just install' in the iphone-mic checkout once" >&2
        exit 1
      fi
      found=0
      device=$(python3 ${self}/tools/usbmux-id.py) || found=$?
      if [ "$found" -eq 3 ]; then
        echo "phone not plugged in; will try again later"
        exit 0
      elif [ "$found" -ne 0 ]; then
        exit "$found" # usbmuxd is missing or stuck, as printed above
      fi
      echo "renewing the app (reinstalling closes it on the phone; reopen it)"
      plumesign sign -p "$ipa" --apple-id --register-and-install --udid "$device"
      mkdir -p "$(dirname "$stamp")"
      touch "$stamp"
    '';
  };
in
{
  options.services.iphone-mic = {
    enable = lib.mkEnableOption "the iPhone-as-microphone daemon, exposing an \"iPhone Mic\" PipeWire source";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${system}.default;
      defaultText = lib.literalExpression "iphone-mic.packages.\${system}.default";
    };

    latencyMs = lib.mkOption {
      type = lib.types.ints.between 5 1000;
      default = 40;
      description = "Audio buffered against network jitter. Lower means less delay but more risk of dropouts.";
    };

    camera = {
      enable = lib.mkEnableOption ''
        the phone's camera as a webcam called "iPhone Camera". Loads the
        v4l2loopback kernel module, whose virtual device any app can use. The
        phone only films while an app has that camera open and the Camera switch
        in the phone app is on'';

      size = lib.mkOption {
        type = lib.types.strMatching "[0-9]+x[0-9]+";
        default = "1280x720";
        example = "1920x1080";
        description = "Size of the picture.";
      };

      fps = lib.mkOption {
        type = lib.types.ints.between 1 60;
        default = 30;
        description = "Frames per second.";
      };

      deviceNumber = lib.mkOption {
        type = lib.types.ints.between 0 63;
        default = 50;
        description = "The N of `/dev/videoN`; high, to stay clear of real webcams.";
      };
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "--camera-kbps=20000" ];
      description = "More arguments for the daemon, see `iphone-mic --help`.";
    };

    wifi.enable = lib.mkEnableOption ''
      finding the phone on Wi-Fi (its "Allow Wi-Fi" switch must be on) when it's
      not plugged in. Opens UDP 5353 for mDNS replies'';

    renew = {
      enable = lib.mkEnableOption ''
        re-signing and reinstalling the phone app before its free-Apple-ID
        signature expires (7 days). An hourly user timer renews once the last
        renewal is `afterDays` old and the phone is plugged in. Needs a saved
        plumesign login (`plumesign account login`, once, interactively)'';

      ipa = lib.mkOption {
        type = lib.types.str;
        example = "~/Projects/iphone-mic/_build/iPhoneMic.ipa";
        description = "Unsigned IPA to install, as built by `just ipa` / `just install`. A leading `~` means the user's home.";
      };

      afterDays = lib.mkOption {
        type = lib.types.ints.between 1 6;
        default = 5;
        description = "Renew once the last renewal is this many days old.";
      };

      plumesign = lib.mkOption {
        type = lib.types.package;
        default = self.packages.${system}.plumesign;
        defaultText = lib.literalExpression "iphone-mic.packages.\${system}.plumesign";
      };
    };

    bluetooth.enable = lib.mkEnableOption ''
      Bluetooth mode: the PC acts as an A2DP speaker the phone streams its mic to.
      Turns the Bluetooth stack on'';
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        # USB mode talks to the phone through usbmuxd (daemon + udev rules).
        services.usbmuxd.enable = true;
        environment.systemPackages = [ cfg.package ];

        systemd.user.services.iphone-mic = {
          description = "iPhone as a microphone";
          wantedBy = [ "pipewire.service" ];
          after = [ "pipewire.service" ];
          bindsTo = [ "pipewire.service" ];
          serviceConfig = {
            ExecStart = lib.escapeShellArgs (
              [
                (lib.getExe cfg.package)
                "--latency-ms"
                (toString cfg.latencyMs)
              ]
              ++ lib.optional cfg.wifi.enable "--wifi"
              ++ lib.optionals cfg.camera.enable [
                "--camera"
                "--camera-size=${cfg.camera.size}"
                "--camera-fps=${toString cfg.camera.fps}"
              ]
              ++ cfg.extraArgs
            );
            Restart = "on-failure";
            RestartSec = 2;
          };
        };
      }

      (lib.mkIf cfg.renew.enable {
        environment.systemPackages = [ renewScript ];
        systemd.user.services.iphone-mic-renew = {
          description = "Renew the iphone-mic app's 7-day signature";
          serviceConfig = {
            Type = "oneshot";
            ExecStart = lib.getExe renewScript;
            # A oneshot has no time limit by default, and a stuck run would block
            # every later one.
            TimeoutStartSec = "15min";
          };
        };
        systemd.user.timers.iphone-mic-renew = {
          wantedBy = [ "timers.target" ];
          timerConfig = {
            OnCalendar = "hourly";
            Persistent = true;
            RandomizedDelaySec = "5m";
          };
        };
      })

      (lib.mkIf cfg.camera.enable {
        boot.extraModulePackages = [ config.boot.kernelPackages.v4l2loopback ];
        boot.kernelModules = [ "v4l2loopback" ];
        # exclusive_caps: browsers skip devices that claim to be outputs too.
        # The daemon finds the device by this label.
        boot.extraModprobeConfig = ''
          options v4l2loopback devices=1 video_nr=${toString cfg.camera.deviceNumber} card_label="iPhone Camera" exclusive_caps=1
        '';
      })

      (lib.mkIf cfg.wifi.enable {
        # mDNS answers arrive as unsolicited multicast; the stream itself is an
        # outgoing TCP connection and needs no rule.
        networking.firewall.allowedUDPPorts = [ 5353 ];
      })

      (lib.mkIf cfg.bluetooth.enable {
        assertions = [
          {
            assertion = !(lib.elem "bluetooth" config.boot.blacklistedKernelModules);
            message = "services.iphone-mic.bluetooth needs the bluetooth kernel modules, but they are in boot.blacklistedKernelModules.";
          }
        ];
        hardware.bluetooth.enable = true;
        # Let the phone stream *to* the PC (the a2dp_sink role).
        services.pipewire.wireplumber.extraConfig."51-iphone-mic-a2dp-sink" = {
          "monitor.bluez.properties"."bluez5.roles" = [
            "a2dp_sink"
            "a2dp_source"
            "hfp_hf"
            "hfp_ag"
          ];
        };
      })
    ]
  );
}
