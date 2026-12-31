# 0.1.8+unofficial.1

An unofficial build of [blackshark-linux](https://github.com/RiskRunner0/blackshark-linux), based on the
official 0.1.8. Tested on a BlackShark V3 Pro for PC (NiKo Edition, firmware 1.4.4) with its 2.4 GHz dongle, on
Fedora KDE with Wayland and PipeWire.

## Fixed

- **EQ presets now switch.** 0.1.8 sent the command with the preset marked inactive, so the headset accepted it
  and stayed on the old one.
- **Switching presets no longer overwrites their curves.** 0.1.8 wrote its own curve into the preset each time.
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
- **Tray.** Clicking the icon opens the GUI, quitting it closes the GUI, and it can start at login (GUI, Advanced
  tab). The GUI and the tray each run only once.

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
