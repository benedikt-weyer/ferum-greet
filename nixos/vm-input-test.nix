# Drives the greeter's text input in a VM: caret movement, Ctrl+Backspace,
# the password eye toggle, and a wrong-then-right password login.
{ pkgs, ferum-greet-module }:

pkgs.testers.runNixOSTest {
  name = "ferum-greet-input";

  nodes.machine = { config, pkgs, ... }: {
    imports = [ ferum-greet-module ];

    services.ferum-greet = {
      enable = true;
      rememberLastUser = false;
      background.kind = "color";
      background.color = { r = 20; g = 24; b = 32; };
      sessions = [
        { name = "Test shell"; exec = "/run/current-system/sw/bin/bash -l"; }
      ];
    };

    users.users.alice = {
      isNormalUser = true;
      password = "hunter2";
    };

    virtualisation.graphics = true;
    virtualisation.memorySize = 2048;
    # The default pointer is an absolute-position tablet; the greeter reads
    # relative pointers, so give the VM a plain mouse too.
    virtualisation.qemu.options = [ "-device" "usb-mouse" ];
  };

  testScript = ''
    machine.start()
    machine.wait_for_unit("greetd.service")
    log_file = "/var/lib/ferum-greet/ferum-greet.log"
    machine.wait_until_succeeds(f"grep -q 'display 0:' {log_file}")
    machine.sleep(3)
    machine.screenshot("01-empty")
    # Route mouse events to the relative USB mouse (QEMU's active mouse is
    # otherwise the absolute vmmouse, which the greeter does not read).
    machine.send_monitor_command("mouse_set 3")

    machine.send_chars("alice")
    machine.send_key("tab")
    machine.send_chars("wrongpass")
    machine.sleep(1)
    machine.screenshot("02-typed")

    def click_eye():
        # The cursor starts at the screen center and is clamped at the
        # edges: drive it to the top-left, then to the eye icon.
        # QEMU's USB mouse delivers at most 127 units per report and sums
        # moves that are still queued, so let each move drain first.
        machine.send_monitor_command("mouse_move -3000 -3000")
        machine.sleep(3)
        machine.send_monitor_command("mouse_move 796 392")
        machine.sleep(3)
        machine.send_monitor_command("mouse_button 1")
        machine.sleep(1)
        machine.send_monitor_command("mouse_button 0")
        machine.sleep(1)
        # Park the pointer away from the icon so it doesn't cover it.
        machine.send_monitor_command("mouse_move 120 150")
        machine.sleep(3)

    click_eye()
    machine.screenshot("02b-revealed")

    # Caret movement: four steps left, then insert in the middle.
    for _ in range(4):
        machine.send_key("left")
    machine.send_chars("XY")
    machine.sleep(1)
    machine.screenshot("03-inserted-mid")

    # Home + Delete removes the first character.
    machine.send_key("home")
    machine.send_key("delete")
    machine.sleep(1)
    machine.screenshot("04-home-delete")

    # Ctrl+Backspace empties the field.
    machine.send_key("ctrl-backspace")
    machine.sleep(1)
    machine.screenshot("05-cleared")

    # Hide again and check the text is masked.
    machine.send_chars("secretword")
    machine.sleep(1)
    click_eye()
    machine.screenshot("05b-hidden")
    machine.send_key("ctrl-backspace")

    # Wrong password, then the right one: the retry must not be refused.
    machine.send_chars("wrongpass\n")
    machine.sleep(5)
    machine.screenshot("06-wrong-password")
    machine.send_chars("hunter2\n")
    machine.wait_until_succeeds("pgrep -u alice bash", timeout=60)
  '';
}
