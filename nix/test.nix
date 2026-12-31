# The whole Linux side of the camera in a VM: the NixOS module, a real
# v4l2loopback device, the daemon as a user service, and fake-phone in place of
# the app. Run with `nix build .#checks.x86_64-linux.camera -L`.
{
  pkgs,
  self,
}:
let
  daemon = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
in
pkgs.testers.runNixOSTest {
  name = "iphone-mic-camera";

  nodes.machine =
    { lib, ... }:
    {
      imports = [ self.nixosModules.default ];
      virtualisation.cores = 4;
      virtualisation.memorySize = 2048;
      services.iphone-mic = {
        enable = true;
        camera.enable = true;
        extraArgs = [ "--tcp=127.0.0.1:50505" ];
      };
      services.pipewire.enable = true;
      fonts.packages = [ pkgs.dejavu_fonts ];
      environment.systemPackages = [
        pkgs.ffmpeg-headless
        pkgs.v4l-utils
      ];
      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
        linger = true;
        extraGroups = [ "video" ]; # no seat in the VM, so no uaccess ACL
      };
      systemd.services = lib.genAttrs [ "fake-phone" "fake-phone-paused" ] (name: {
        # -ugly has the encoder.
        environment.GST_PLUGIN_SYSTEM_PATH_1_0 = "${pkgs.gst_all_1.gst-plugins-ugly}/lib/gstreamer-1.0";
        serviceConfig.ExecStart =
          "${daemon}/bin/fake-phone --camera" + lib.optionalString (name != "fake-phone") " --camera-paused";
      });
    };

  testScript = ''
    import time

    DEV = "/dev/video50"
    AS_ALICE = "sudo -u alice XDG_RUNTIME_DIR=/run/user/1000 "

    def pixel(name, x, y):
        """RGB of one pixel of a captured frame."""
        out = machine.succeed(
            f"ffmpeg -v error -i /tmp/{name}.png -vf crop=2:2:{x}:{y},scale=1:1 "
            "-f rawvideo -pix_fmt rgb24 - | od -An -tu1"
        )
        rgb = tuple(int(v) for v in out.split())
        print(f"{name} at {x},{y}: {rgb}")
        return rgb

    def capture(name, seconds):
        """Watches the camera like an app would and keeps the last picture."""
        machine.succeed(
            f"timeout 30 {AS_ALICE} ffmpeg -v error -f v4l2 -i {DEV} -t {seconds} "
            f"-update 1 -y /tmp/{name}.png"
        )

    def near(got, want, slack=40):
        return all(abs(g - w) <= slack for g, w in zip(got, want))

    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("user@1000.service")
    machine.succeed("systemctl --user -M alice@ start pipewire.service iphone-mic.service")
    machine.wait_until_succeeds("journalctl _UID=1000 | grep -q \"camera '/dev/video50' ready\"", timeout=30)
    print(machine.succeed(f"v4l2-ctl -d {DEV} --all"))
    machine.succeed(f"v4l2-ctl -d {DEV} --info | grep -q 'iPhone Camera'")
    machine.succeed(f"v4l2-ctl -d {DEV} --info | grep -q 'Video Capture'")

    with subtest("without a phone, apps get a card instead of hanging"):
        capture("nophone", 3)
        assert near(pixel("nophone", 10, 10), (28, 31, 36)), "expected the dark card"

    with subtest("nobody watching: the phone's camera is left alone"):
        machine.succeed("systemctl start fake-phone.service")
        machine.wait_until_succeeds("journalctl -u fake-phone | grep -q 'fake camera on'")
        time.sleep(8)
        machine.fail("journalctl -u fake-phone | grep -q 'camera client connected'")
        print(machine.succeed(f"{AS_ALICE} iphone-mic camera"))
        machine.succeed(f"{AS_ALICE} iphone-mic camera | grep -q idle")
        machine.fail(f"{AS_ALICE} iphone-mic camera --torch on")

    with subtest("an app opens the camera: live picture"):
        capture("live", 6)
        # videotestsrc's bars: white on the left, blue on the right.
        assert near(pixel("live", 60, 100), (255, 255, 255)), "expected the white bar"
        assert near(pixel("live", 1220, 100), (0, 0, 255)), "expected the blue bar"

    with subtest("controls reach the phone while it's in use"):
        machine.succeed(
            f"systemd-run --unit watcher --uid alice ffmpeg -v error -f v4l2 -i {DEV} "
            "-vf fps=2 -update 1 -y /tmp/watch.png"
        )
        machine.wait_until_succeeds(f"{AS_ALICE} iphone-mic camera | grep -q 'lens: wide'", timeout=20)
        out = machine.succeed(f"{AS_ALICE} iphone-mic camera --lens front --zoom 2 --focus-lock on")
        print(out)
        assert "lens: front" in out and "zoom: 2.0" in out and "focus lock: on" in out, out
        out = machine.fail(f"{AS_ALICE} iphone-mic camera --lens tele 2>&1")
        assert "no tele lens" in out, out
        time.sleep(3)
        machine.succeed("cp /tmp/watch.png /tmp/front.png")
        assert near(pixel("front", 640, 360), (255, 0, 0)), "expected the front test picture"
        assert near(pixel("front", 60, 360), (0, 0, 0)), "expected black bars around an upright picture"

    with subtest("the phone goes away and comes back"):
        machine.succeed("systemctl stop fake-phone.service")
        time.sleep(4)
        machine.succeed("cp /tmp/watch.png /tmp/gone.png")
        assert near(pixel("gone", 10, 10), (28, 31, 36)), "expected the card"
        machine.succeed("systemctl start fake-phone.service")
        time.sleep(5)
        machine.succeed("cp /tmp/watch.png /tmp/back.png")
        assert near(pixel("back", 60, 100), (255, 255, 255)), "expected the live picture again"

    with subtest("the app closes the camera: so does the phone"):
        machine.succeed("systemctl stop watcher.service")
        machine.wait_until_succeeds("journalctl _UID=1000 | grep -q 'camera off'", timeout=15)

    with subtest("the app is in the background: the card says so"):
        machine.succeed("systemctl stop fake-phone.service")
        machine.succeed("systemctl start fake-phone-paused.service")
        machine.wait_until_succeeds("journalctl -u fake-phone-paused | grep -q 'fake camera on'")
        capture("paused", 4)
        assert near(pixel("paused", 10, 10), (28, 31, 36)), "expected the card"
        machine.succeed("journalctl _UID=1000 | grep -q 'The camera is paused'")

    with subtest("the microphone still works next to it"):
        machine.succeed("journalctl _UID=1000 | grep -q 'streaming 48000 Hz'")

    print(machine.succeed("journalctl _UID=1000 -t iphone-mic -o cat"))
    for name in ["nophone", "live", "front", "back", "paused"]:
        machine.copy_from_machine(f"/tmp/{name}.png")
  '';
}
