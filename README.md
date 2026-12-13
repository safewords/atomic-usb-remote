# atomic-usb-remote

Plug a USB device into any node of a Kubernetes cluster running
[atomic-usb](https://github.com/safewords/kubevirt-atomic-usb), and attach it, on demand, to a
Windows, Linux or Mac computer anywhere. The computer sees an ordinary USB device being plugged
in, and loads whatever driver it would load for that device on a local port: a printer prints
through its normal driver, a scanner scans, a security key signs.

```
 device ─ node ── atomic-usb exporter ──usbredir──▶ gateway ══WebSocket/TLS══▶ agent ──▶ OS USB stack
          (cluster)                                 (cluster)                (computer)  (virtual host controller)
```

- **atomic-usb** publishes every plugged-in device as a `UsbDevice` and leases it to one holder
  at a time. The gateway leases a device for a computer with an *external* claim (atomic-usb
  0.3.0+), so a device is used by a VM or a remote computer, never both.
- **The gateway** (in the cluster) authenticates computers, leases devices for them, and relays
  the device's usbredir stream over a WebSocket over TLS: on the LAN with its own certificate,
  which agents pin, or behind an ordinary HTTPS ingress (it pings every 25 s, under proxies' idle
  limits).
- **The agent** (on the computer) runs as a service, keeps the devices you chose attached, and
  re-attaches them when they come back: replugged, moved to another node, released by whoever
  held them, or after the network dropped.

## Operating systems

| | How the device is plugged in | Status |
|---|---|---|
| Windows 10/11 x64, ARM64 | The agent is a USB/IP server on loopback; [usbip-win2](https://github.com/vadimgrn/usbip-win2) (Microsoft-signed drivers) attaches it | Built; install usbip-win2 first |
| Linux | Same, with the kernel's `vhci_hcd` and `usbip` | Verified against a real kernel (below) |
| macOS | Apple's user-mode USB host controller, `IOUSBHostControllerInterface` | Built, not yet run. Needs Apple's `com.apple.developer.usb.host-controller-interface` entitlement, or a development Mac with entitlement checks relaxed: [docs/macos.md](docs/macos.md) |

macOS has no USB/IP client, and a kernel extension is not an option on current macOS. The only
supported way to make a remote device appear on its USB bus is a user-mode host controller, which
Apple restricts to developer teams it grants an entitlement to. `atomic-usb-remote doctor` says
whether a Mac can run it.

Isochronous transfers (webcams, audio interfaces) are not bridged yet; everything with
control, bulk and interrupt endpoints is (printers, scanners, serial adapters, storage, HID,
security keys, label printers, card readers).

## Setting up the cluster

1. atomic-usb 0.3.0 or later, with its CRDs applied by hand after the upgrade (Helm never
   upgrades CRDs):
   `kubectl apply -f https://raw.githubusercontent.com/safewords/kubevirt-atomic-usb/main/charts/atomic-usb/crds/crds.yaml`
2. A token per computer, stored as its hash:

   ```bash
   TOKEN=$(openssl rand -base64 32); echo "$TOKEN"; printf %s "$TOKEN" | sha256sum
   ```

3. The gateway, in atomic-usb's namespace. On the LAN only (nothing published to the internet):
   its own LoadBalancer address, IPv4 only, and a self-signed certificate the chart generates once
   and keeps, which agents pin at `login`:

   ```yaml
   # values.yaml
   service:
     type: LoadBalancer
     annotations: { metallb.io/loadBalancerIPs: 10.0.69.9 }
     loadBalancerSourceRanges: [10.0.0.0/16]
   tls:
     dnsNames: [usb.local]
     ipAddresses: [10.0.69.9]
   existingComputersSecret: atomic-usb-remote-computers   # or list `computers:` here
   ```

   ```bash
   helm install atomic-usb-remote oci://ghcr.io/safewords/charts/atomic-usb-remote -n atomic-usb -f values.yaml
   ```

   Then give the address a name on the LAN (`usb.local` by mDNS, or a DNS record). For a public
   gateway instead: `tls.enabled: false` and `ingress.enabled: true` behind a TLS-terminating proxy.

## On each computer

Windows: install usbip-win2, then run in an administrator terminal. Linux: `apt install usbip`.

```
atomic-usb-remote login --gateway https://usb.local    # compare the fingerprint, then paste the token
atomic-usb-remote service install
atomic-usb-remote list
atomic-usb-remote attach usb-04f9-0042-e78123
atomic-usb-remote status
atomic-usb-remote detach usb-04f9-0042-e78123
```

`attach` and `detach` only edit the configuration (`%ProgramData%\atomic-usb-remote\config.toml`,
`/Library/Application Support/atomic-usb-remote/config.toml`, `/etc/atomic-usb-remote/config.toml`,
readable by administrators only); the service picks the change up within a second. While another
holder has the device, the agent waits in line for it.


### The management window

`atomic-usb-remote gui` opens a native window (Windows and macOS; no browser involved). It
does what the commands do: log in to a gateway (showing a self-signed certificate's fingerprint
to compare before trusting it), list the devices this computer may use with their state, and
attach or detach them. It edits the same configuration the service reads, so closing it unplugs
nothing. Changing that configuration needs the same rights as the commands: run it as
administrator (Windows) or with `sudo` (macOS) when the configuration is the system one.

## Layout

| | |
|---|---|
| `crates/usbredir` | usbredir guest (the side QEMU plays), from `usbredirproto.h`; a simulated device (`fake` feature) for tests |
| `crates/usbip` | USB/IP server that turns URBs into usbredir packets |
| `crates/api` | Gateway ↔ agent messages |
| `gateway/` | The gateway, with a Kubernetes backend |
| `client/` | The agent, `atomic-usb-remote` |
| `charts/atomic-usb-remote` | Helm chart for the gateway |

## Testing

`.githooks/pre-commit` runs fmt, clippy and the tests (`git config core.hooksPath .githooks`).
CI runs none of them; it builds and publishes.

The real-kernel check: in a privileged Linux container (Docker Desktop's kernel has `vhci_hcd`),
the simulated printer was attached with `usbip attach` through the bridge, enumerated by the
kernel, bound by `usblp`, and bytes written to `/dev/usb/lp0` reached it. The same run through the
agent and the gateway's HTTP surface (`gateway/examples/fake_gateway.rs`): login, list, attach,
print, detach. Windows has only been compiled (`--target x86_64-pc-windows-msvc`), not run.

## License

MIT or Apache-2.0.
