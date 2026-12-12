# macOS

macOS has no USB/IP client, and current macOS does not load third-party kernel extensions for
this kind of work. The supported way to make a remote device appear on a Mac's USB bus is a
**user-mode USB host controller**: `IOUSBHostControllerInterface` in IOUSBHost.framework. The
agent creates one controller with one root port per attached device; macOS enumerates the device
on it and loads the same driver it would for a device on a real port.

Apple restricts that class to processes signed with the
`com.apple.developer.usb.host-controller-interface` entitlement, and grants the entitlement per
developer team. So there are two ways to run the Mac agent:

| | Who can run it | Signing |
|---|---|---|
| **Production** | Any Mac, security settings untouched | Developer ID + a provisioning profile carrying the entitlement, from a team Apple granted it to |
| **Development** | Only a Mac with entitlement checks relaxed (below) | Ad hoc: `scripts/sign-macos-dev.sh` |

## Production: getting the entitlement

1. An Apple Developer Program membership for the team that will sign the agent.
2. Request the entitlement from Apple (Certificates, Identifiers & Profiles → the app ID →
   capability requests), describing the use: attaching USB devices from a company's own servers.
3. Once granted: an app ID with the capability, a Developer ID provisioning profile, and the
   agent signed with that profile and `client/macos/entitlements.plist`, then notarized. A bare
   command-line binary cannot carry a provisioning profile, so the release build will have to be
   wrapped in an app bundle (`Contents/embedded.provisionprofile`); that packaging is not written
   yet.

Until then, Macs cannot run the agent without the development setup.

## Development: relaxing the entitlement check on one Mac

This turns off protections for the **whole Mac**, not just this program: any software on it can
then claim entitlements Apple did not grant, and System Integrity Protection no longer guards
system files. Do it on a development machine only, never on one staff use day to day.

1. **Disable System Integrity Protection.** Shut down; hold the power button until "Loading
   startup options" appears; Options → Continue; Utilities → Terminal:

   ```bash
   csrutil disable
   ```

   Restart. `csrutil status` should say `disabled`.

2. **Relax AMFI's entitlement check** (needs SIP disabled to take effect), then restart:

   ```bash
   sudo nvram boot-args="amfi_get_out_of_my_way=1"
   ```

   After the restart, `nvram boot-args` shows `amfi_get_out_of_my_way=1`.

3. **Build and sign** the agent ad hoc with the entitlement:

   ```bash
   scripts/sign-macos-dev.sh
   ```

   `atomic-usb-remote doctor` reports whether the binary carries the entitlement and whether the
   checks are relaxed.

4. **Try it without a cluster**: `scripts/try-macos.sh` runs a local gateway in front of a
   simulated printer and attaches it. While it runs, the printer appears in
   `system_profiler SPUSBDataType` and `ioreg -p IOUSB`, and in System Settings → Printers as a
   USB printer.

### Undoing it

```bash
sudo nvram -d boot-args
```

Then, from Recovery's Terminal, `csrutil enable`, and restart.

## How it works

`client/macos/hci.m` is an Objective-C shim around the controller, port, device and endpoint
state machines Apple provides (`IOUSBHostCI*StateMachine`), following the command handling the
SDK headers document. It powers the port, reports the device connected at its usbredir speed,
answers resets with a U0 link, assigns address 1 on DeviceCreate, and tracks endpoints. When a
doorbell rings it reads the endpoint's transfer ring (a SETUP, optional data and STATUS message
for control transfers; one normal message for bulk and interrupt), hands the transfer to Rust,
and completes the ring messages when the result comes back. `client/src/host/macos.rs` performs
transfers over usbredir exactly as the USB/IP bridge does: SET_CONFIGURATION and SET_INTERFACE as
usbredir's own packets, interrupt IN from the host's stream.

Not supported: isochronous endpoints (webcams, audio), and USB 3 streams.

## What has been verified

- The shim compiles against the macOS 27 SDK with all warnings as errors, links to
  IOUSBHost.framework, and an unsigned build fails cleanly with the entitlement message.
- With the checks still enforced, macOS kills the ad hoc signed build at launch (exit 137), as
  expected.

- 2026-12-11, on this dev Mac (SIP off, `amfi_get_out_of_my_way=1`), against the production
  gateway on the LAN: a Zebra GK420t on a cluster node enumerated fully (descriptors, strings,
  SET_CONFIGURATION, bulk endpoints created). It showed in System Information under
  `AppleUSBUserHCI`, and CUPS listed it as
  `usb://Zebra%20Technologies/ZTC%20GK420t?serial=29J212402352`. Printing to it was not tried.
- What the kernel needs, learned from that run:
  - SETUP and STATUS stages complete with length 0. Only the data stage carries a length;
    a STATUS completion with a length halts the endpoint.
  - On EndpointPause, send no completion for the transfer in flight. Inventing an EndpointStopped
    completion is answered with a controller exception, type 11 (ProtocolError), and the
    controller is torn down.

  The shim logs every command at debug level (`RUST_LOG=atomic_usb_remote::host::macos=debug`).
- Oldest macOS it works on: unknown. The SDK headers date the class to 2020.
