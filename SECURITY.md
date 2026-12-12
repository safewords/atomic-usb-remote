# Security

- **Computer tokens** are random secrets; the gateway stores only their SHA-256 and compares in
  constant time. Each computer may attach only the devices its globs allow, and sees only those
  in `list`. Revoke a computer by removing it from the list: the file is re-read on change.
- **Transport**: the agent refuses gateway URLs that are not `https://` (plain `http://` is
  accepted for loopback testing only). On the LAN the gateway serves TLS itself with a
  self-signed certificate; `login` shows its SHA-256 fingerprint to compare with the cluster's
  (or takes `--fingerprint`), and from then on the agent accepts only that certificate, so a
  machine on the LAN cannot impersonate the gateway or read tokens and device traffic. A gateway
  with a publicly trusted certificate is checked against the system's trust store instead.
- **Exposure**: the LAN shape is a LoadBalancer address, IPv4 only (a dual-stack pool can hand out
  a globally routable IPv6 address), with `loadBalancerSourceRanges` limited to the LAN.
- **Inside the cluster** the gateway reaches atomic-usb's exporters with atomic-usb's pre-shared
  key and an HMAC handshake, and only while it holds a lease on the device.
- **On the computer** the USB/IP server listens on 127.0.0.1, on a fresh port per attachment,
  and serves one import. A device attached to a computer can do whatever a device plugged into it
  could (including a keyboard typing): only allow computers the devices you would plug into them.
- Report vulnerabilities privately to the maintainers, not in public issues.
