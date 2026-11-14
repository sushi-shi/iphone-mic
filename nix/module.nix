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
in
{
  options.services.iphone-mic = {
    enable = lib.mkEnableOption "the iPhone-as-microphone daemon (USB mode), exposing an \"iPhone Mic\" PipeWire source";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "iphone-mic.packages.\${system}.default";
    };

    latencyMs = lib.mkOption {
      type = lib.types.ints.between 5 1000;
      default = 40;
      description = "Audio buffered against network jitter. Lower means less delay but more risk of dropouts.";
    };

    wifi.enable = lib.mkEnableOption ''
      finding the phone on Wi-Fi (its "Allow Wi-Fi" switch must be on) when it's
      not plugged in. Opens UDP 5353 for mDNS replies'';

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
            );
            Restart = "on-failure";
            RestartSec = 2;
          };
        };
      }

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
