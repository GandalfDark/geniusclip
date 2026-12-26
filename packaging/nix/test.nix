# nix build .#checks.x86_64-linux.vm -L
# A NixOS machine with the module: the app is installed, may read the screen
# without a password, and opens its window. (Capture itself needs a real GPU.)
{ self, pkgs }:

pkgs.testers.runNixOSTest {
  name = "geniusclip";

  nodes.machine = {
    imports = [
      self.nixosModules.default
      "${pkgs.path}/nixos/tests/common/user-account.nix"
      "${pkgs.path}/nixos/tests/common/x11.nix"
    ];
    programs.geniusclip.enable = true;
    test-support.displayManager.auto.user = "alice";
    virtualisation.memorySize = 2048;
    environment.systemPackages = [ pkgs.libcap ];
  };

  enableOCR = false;

  testScript = ''
    machine.wait_for_x()
    # The test runs as root: let it look at the user's screen.
    machine.wait_for_file("/home/alice/.Xauthority")
    machine.succeed("xauth merge /home/alice/.Xauthority")
    machine.succeed("geniusclip --version | grep -F '${self.packages.${pkgs.stdenv.hostPlatform.system}.geniusclip.version}'")
    machine.succeed("getcap /run/wrappers/bin/gsr-kms-server | grep cap_sys_admin")
    machine.succeed("test -e /run/current-system/sw/share/applications/com.geniusclip.app.desktop")
    # Nothing runs yet: a command says so and opens no window.
    machine.fail("su - alice -c 'DISPLAY=:0 geniusclip save-clip'")
    machine.execute("su - alice -c 'DISPLAY=:0 geniusclip >/tmp/app.log 2>&1 &' >&2")
    machine.wait_for_window("GeniusClip", timeout=90)
    machine.sleep(8)
    machine.screenshot("geniusclip")
    print(machine.succeed("cat /tmp/app.log"))
    machine.fail("grep -i panicked /tmp/app.log")
    machine.succeed("su - alice -c 'DISPLAY=:0 geniusclip toggle-replay'")
  '';
}
