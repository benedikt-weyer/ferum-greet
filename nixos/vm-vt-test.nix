# A NixOS VM test for switching virtual terminals from the greeter:
# Ctrl+Alt+F3 must bring up tty3 with a working keyboard (the greeter grabs
# every keyboard, so the kernel never sees that chord on its own), nothing
# typed there may reach the greeter, and Ctrl+Alt+F1 - handled by the kernel
# on tty3 - must hand the display and keyboard back. A switch made from
# outside (`chvt`) must be followed too.
{ pkgs, ferum-greet-module }:

pkgs.testers.runNixOSTest {
  name = "ferum-greet-vt-switch";

  nodes.machine = { config, pkgs, ... }: {
    imports = [ ferum-greet-module ];

    services.ferum-greet = {
      enable = true;
      background.kind = "color";
      background.color = { r = 20; g = 24; b = 32; };
      sessions = [
        { name = "Test shell"; exec = "/run/current-system/sw/bin/bash -l"; }
      ];
    };

    users.users.alice = {
      isNormalUser = true;
      password = "correct-horse-battery-staple";
    };

    virtualisation.graphics = true;
    virtualisation.memorySize = 2048;
  };

  testScript = ''
    log_file = "/var/lib/ferum-greet/ferum-greet.log"

    def alice_sessions_off_tty3():
        # A greetd login by the greeter would show up as a login session
        # (class "user") of alice's that isn't the getty one on tty3; her
        # systemd --user manager has a session of class "manager", no tty.
        out = machine.succeed("loginctl list-sessions --no-legend")
        rows = [l.split() for l in out.splitlines()]
        return [r for r in rows if r[2] == "alice" and r[5] == "user" and r[6] != "tty3"]

    machine.start()
    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("greetd.service")
    machine.wait_until_succeeds(f"grep -q 'display 0:' {log_file}")
    machine.wait_until_succeeds(f"grep -q 'running on VT 1' {log_file}", timeout=20)
    machine.succeed("test \"$(fgconsole)\" = 1")

    with subtest("Ctrl+Alt+F3 switches to tty3"):
        machine.send_key("ctrl-alt-f3")
        machine.wait_until_succeeds("test \"$(fgconsole)\" = 3")
        machine.wait_until_succeeds(f"grep -q 'switching to VT 3' {log_file}")
        # Not mistaken for having been switched back while the switch was
        # still pending.
        machine.sleep(2)
        machine.fail(f"grep -q 'back on VT 1' {log_file}")

    with subtest("tty3 gets the keyboard, and the greeter none of it"):
        machine.wait_until_tty_matches("3", "login: ")
        machine.send_chars("alice\n")
        machine.wait_until_tty_matches("3", "Password: ")
        machine.send_chars("correct-horse-battery-staple\n")
        machine.wait_until_succeeds("loginctl list-sessions --no-legend | grep alice | grep -q tty3")
        machine.send_chars("echo typed-on-tty3 > /tmp/tty3-ok\n")
        machine.wait_for_file("/tmp/tty3-ok")
        machine.succeed("pgrep -u greeter -f ferum-greet")
        assert alice_sessions_off_tty3() == [], alice_sessions_off_tty3()

    with subtest("Ctrl+Alt+F1 on tty3 returns to the greeter"):
        machine.send_key("ctrl-alt-f1")
        machine.wait_until_succeeds("test \"$(fgconsole)\" = 1")
        machine.wait_until_succeeds(f"grep -q 'back on VT 1' {log_file}")

    with subtest("the greeter has the keyboard again"):
        machine.send_chars("alice\n")
        machine.sleep(1)
        machine.send_chars("wrong-password\n")
        machine.wait_until_succeeds(f"grep -q 'authentication failed' {log_file}")
        machine.screenshot("greeter-after-return")

    with subtest("a switch from outside (chvt) is followed"):
        machine.succeed("chvt 3")
        machine.wait_until_succeeds(f"grep -q 'VT 3 is in front, releasing' {log_file}")
        machine.send_chars("echo chvt-ok > /tmp/chvt-ok\n")
        machine.wait_for_file("/tmp/chvt-ok")
        machine.succeed("chvt 1")
        machine.wait_until_succeeds(f"test \"$(grep -c 'back on VT 1' {log_file})\" -ge 2")
        machine.succeed("pgrep -u greeter -f ferum-greet")
  '';
}
