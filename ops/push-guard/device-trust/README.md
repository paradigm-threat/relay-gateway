# Phone approvals

A signed-in app can ask to publish, but only a trusted device can approve. The phone signs a short-lived SSH
certificate for one exact commit, or for one repo and branch for up to an hour. Git keeps it inside the commit's
signature, so every server can check it without asking anyone.

- `relay-trust` (crate `ct-trust` in clevertree-components) makes requests and does all the checking.
- `devices.json` is the signed device list. Each version is signed by a device allowed to change it, or by the
  printed recovery key. The first is signed by a key in `root_signers`. Device names in it are public.
- `suspended` only ever grows. Any signed-in owner session can add to it. A device is trusted again only through a
  new signed list.
- The main server applies changes from the drop folder. The others copy the list every minute, and refuse phone
  approvals when they haven't been able to confirm it for an hour.
- Keys in `allowed_signers` keep working. Remove them there once the phone has taken over.

`install.sh main|copy` installs it. `../test.sh` runs the attacks (set `RELAY_TRUST_BIN` to include phone approvals).
