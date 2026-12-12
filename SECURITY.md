# Security

- **Computer tokens** are random secrets; the gateway stores only their SHA-256 and compares in
  constant time. Each computer may attach only the devices its globs allow, and sees only those
  in `list`. Revoke a computer by removing it from the list: the file is re-read on change.
- **Transport**: the agent refuses gateway URLs that are not `https://` (plain `http://` is
  accepted for loopback testing only). TLS is terminated at the ingress.
- **Inside the cluster** the gateway reaches atomic-usb's exporters with atomic-usb's pre-shared
  key and an HMAC handshake, and only while it holds a lease on the device.
- **On the computer** the USB/IP server listens on 127.0.0.1, on a fresh port per attachment,
  and serves one import. A device attached to a computer can do whatever a device plugged into it
  could (including a keyboard typing): only allow computers the devices you would plug into them.
- Report vulnerabilities privately to the maintainers, not in public issues.
