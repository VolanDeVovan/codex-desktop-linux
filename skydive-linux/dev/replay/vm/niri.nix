# The replay harness on a real niri: a NixOS VM (QEMU/KVM) with a
# virgl GPU (rendered on the host's GPU) and a plain one, niri on its own
# DRM/KMS backend, PipeWire and xdg-desktop-portal-gnome, which is how niri serves
# screencasts. A nested niri has no screencast; this one does, with cursor
# metadata, at a fractional scale, on a two-monitor layout: a portrait
# monitor at the origin and a 4K one at scale 1.5 at (1080,350).
#
# Not a sandboxed check: the helper's debug binaries and the scenarios come
# from the working tree through a shared folder, so it is built as a test
# driver and run outside the sandbox by dev/replay/run-vm.sh:
#
#   nix-build dev/replay/vm/niri.nix -A driver && ./result/bin/nixos-test-driver
#
# with SKYDIVE_REPLAY_CRATE (the skydive-linux directory) and
# SKYDIVE_REPLAY_OUT (a writable folder for the results) in the environment.
{ pkgs ? import <nixpkgs> { } }:
pkgs.testers.runNixOSTest {
  name = "skydive-replay-niri";
  nodes.machine = { pkgs, lib, ... }: {
    virtualisation = {
      memorySize = 6144;
      cores = 6;
      # A virgl GPU with the 4K head, rendered on the host's GPU through EGL
      # (egl-headless): niri wants a hardware render node (llvmpipe alone
      # gives it none), and the tests' QEMU has no OpenGL, so the full one.
      # The portrait head is a second, plain virtio GPU (a second head of
      # the virgl one stays disconnected under egl-headless); niri copies
      # its frames over.
      qemu.package = lib.mkForce pkgs.qemu_kvm;
      qemu.options = [
        "-vga none"
        "-device virtio-gpu-gl-pci,xres=3840,yres=2160,edid=on"
        "-device virtio-gpu-pci,xres=1920,yres=1080,edid=on"
        "-display egl-headless,rendernode=/dev/dri/renderD128"
      ];
      sharedDirectories = {
        crate = {
          source = ''"$SKYDIVE_REPLAY_CRATE"'';
          target = "/skydive";
        };
        out = {
          source = ''"$SKYDIVE_REPLAY_OUT"'';
          target = "/out";
          writable = true;
        };
      };
    };
    hardware.graphics.enable = true;
    programs.niri.enable = true;
    services.greetd = {
      enable = true;
      settings = {
        initial_session = {
          user = "alice";
          command = "niri-session";
        };
        default_session.command = "${pkgs.greetd}/bin/agreety --cmd niri-session";
      };
    };
    users.users.alice = {
      isNormalUser = true;
      uid = 1000;
      password = "alice";
    };
    services.pipewire = {
      enable = true;
      pulse.enable = false;
    };
    security.rtkit.enable = true;
    environment.systemPackages = [ pkgs.wayland-utils pkgs.grim pkgs.jq pkgs.gdb ];
    # The desk: Virtual-2 turned a quarter at the origin, the
    # 4K Virtual-1 at scale 1.5 beside it and lower. No binds, no
    # startup programs: the probe is the only window.
    environment.etc."niri/config.kdl".text = ''
      prefer-no-csd
      hotkey-overlay { skip-at-startup; }
      layout { background-color "#2f7a96"; gaps 16; }
      cursor { hide-after-inactive-ms 0; }
      output "Virtual-1" {
        mode "3840x2160"
        scale 1.5
        position x=1080 y=350
      }
      output "Virtual-2" {
        mode "1920x1080"
        transform "90"
        position x=0 y=0
      }
      animations { off; }
    '';
  };
  testScript = ''
    import os
    import time

    def shot(name):
        # QEMU cannot photograph a virgl (GL) console: grim, inside.
        machine.execute(
            "su - alice -c 'XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 "
            f"grim /out/{name}.png' >/dev/null 2>&1")

    machine.start()
    machine.wait_until_succeeds("pgrep -u alice -x niri", timeout=180)
    machine.wait_until_succeeds("test -S /run/user/1000/wayland-1", timeout=60)
    machine.sleep(3)
    shot("niri-start")
    args = os.environ.get("SKYDIVE_REPLAY_ARGS", "")
    # The run goes on in the background. When the portal's dialog shows,
    # in-vm.sh asks for a photograph of it before it answers it with a test
    # hand; SKYDIVE_VM_GRANT_KEYS (QEMU key names, comma separated) would
    # have the VM's own keyboard press keys as well.
    machine.succeed(
        f"su - alice -c 'nohup bash /skydive/dev/replay/vm/in-vm.sh {args} >/out/in-vm.log 2>&1 &'")
    keys = [k for k in os.environ.get("SKYDIVE_VM_GRANT_KEYS", "").split(",") if k]
    deadline = time.time() + 3600
    answered = 0
    while time.time() < deadline:
        if machine.execute("test -e /out/status")[0] == 0:
            break
        _, need = machine.execute("ls /out/need-grant-* 2>/dev/null")
        for flag in need.split():
            answered += 1
            shot(f"dialog-{answered}-before")
            # The dialog is answered inside (in-vm.sh); keys here only if
            # SKYDIVE_VM_GRANT_KEYS asks for them.
            for key in keys:
                machine.send_key(key)
                time.sleep(0.6)
            machine.execute(f"rm -f {flag}")
        time.sleep(1)
    shot("niri-end")
    print(machine.succeed("cat /out/in-vm.log"))
  '';
}
