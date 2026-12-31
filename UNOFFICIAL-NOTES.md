# 0.1.9+unofficial.1

An unofficial test build of [blackshark-linux](https://github.com/RiskRunner0/blackshark-linux), based on the
official 0.1.9. It is not made or supported by the upstream project, so please report problems with it on this fork
and not there.

The previous version, 0.1.8+unofficial.1, was tested on a BlackShark V3 Pro for PC (NiKo Edition, firmware 1.4.4)
with its 2.4 GHz dongle, on Fedora KDE with Wayland and PipeWire. This one has only been tested with a simulated
headset so far. Other headsets and desktops are untested.

## Install

Needs 64-bit x86 Linux with systemd and glibc 2.39 or newer (Ubuntu 24.04, Fedora 40, Debian 13). It installs over
an official version or an older unofficial one and keeps your settings:

```bash
tar xzf blackshark-ctl-0.1.9-unofficial.1-x86_64.tar.gz
cd blackshark-ctl-0.1.9-unofficial.1-x86_64
./install.sh
```

The installer closes a running tray and GUI and opens them again. It may ask for your password, for the rule that
lets your user access the dongle. On a first install, replug the dongle afterwards.

## Go back

In the GUI's Advanced tab, undo the Game and Chat outputs and turn off starting the tray at login, if you used them.
Then run `./uninstall.sh` from the same folder, or install the
[official 0.1.9](https://github.com/RiskRunner0/blackshark-linux/releases/tag/v0.1.9) over it.

## New since 0.1.8+unofficial.1

- Everything in the official 0.1.9: security updates for the D-Bus library, an app menu entry, opening the GUI also
  starts the tray, a message when the daemon can't be started, and a warning when the `usbcore.quirks` setting turns
  off the kernel's own fix for the dongle.
- Opening the GUI from the tray and running only one copy of each now use the official version of those features.

## Fixed

- **EQ presets now switch.** The official version sends the command with the preset marked inactive, so the headset
  accepts it and stays on the old one.
- **Switching presets no longer overwrites their curves.** The official version writes its own curve
  into the preset each time.
- **Dropouts.** Nothing is written while the wireless link is down or has only just come back. Settings are held,
  sent once the link has been stable for 6 seconds, checked, and retried at most 3 times.
- **Stale "connected" state.** The link is checked every 30 seconds instead of every 5 minutes, and an unplugged
  dongle is noticed within about 5 seconds.
- **Changes made on the headset itself are kept.** Changing another setting no longer puts them back.

## New

- **Missing bass at power-on.** The daemon switches to another preset and back once per headset power-on. Turn it
  off in the GUI's Audio tab or with `blackshark-ctl eq-refresh off`.
- **The headset's EQ button is followed**, so the app shows the right preset and restores that one.
- **Game and Chat outputs.** If PipeWire shows only one output, the GUI offers to set up both. It asks first, needs
  the administrator password for that step only, and can undo it.
- **Tray.** Quitting it closes the GUI, and starting it at login can be changed in the GUI's Advanced tab.

## Changed

- **PipeWire Routing (Experimental)** is collapsed, and its tab is hidden while it is off. The headset's own Game
  and Chat outputs mostly replace it. Turning it on next to them asks first.

## Known limits

- Recovery from a real wireless dropout has only been tested with a simulated headset.
- The headset does not report being powered on, so the daemon goes by how long it was gone. Off for less than about
  a minute can be missed. Starting the daemon and waking the computer also count as a power-on.
- ANC, sidetone and auto power-off changed on the headset itself are not saved. The saved values return at the next
  reconnect.
- The bass fix also runs on the V3 Pro for Xbox, where it is untested. It is left out on the V2 X HyperSpeed. The
  Game and Chat setup is offered for the PC version only.
- EQ slots 5-8 (`blackshark-ctl eq`) are untested.
- GNOME needs a tray extension such as AppIndicator, which may open the GUI on a double-click instead.

## Credits

- RiskRunner0 and contributors, for blackshark-linux itself.
- João (Numbers-iwnl), for finding that the headset discards settings sent right after it connects, and for the
  original fix: restore them later, check them and retry. The dropout handling here is built on it.
- Upstream has that fix and a follow-up to it on the branch `claude/project-thread-8cw6yd`, not merged when this was
  built. Both commits are included here with their authorship.
- The other changes were written with Claude Code and tested on the headset by the owner of this fork.

Licensed under the GPL-3.0, like the original. The source is the `unofficial` branch of this fork.
