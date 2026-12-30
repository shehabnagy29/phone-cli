## Summary

- What changed and why:

## Verification and tests

- Device, emulator, simulator, or OS version tested (Android over Wi-Fi, USB `adb`, or Android Emulator; iPhone iOS 27+ companion helper over USB, Wi-Fi, or Tailscale; local `vphone.sock`; iPhone WebDriverAgent over isolated tunnel, USB `iproxy`, or iOS Simulator; or offline check):
- Checks run (`blood --all-errors check`, `blood lint`, `blood test`, `bash -n install.sh bench/run.sh`, `node --check bin/blood-phone.js`):

## AI assistance disclosure

- Did you use AI tools to help write this pull request? (Yes / No, and how):
- [ ] I reviewed, understood, and tested every line in this pull request

## Checklist

- [ ] Scoped to one clear change
- [ ] Every commit includes a DCO sign-off (`git commit -s`)
- [ ] Signed the [Lusor CLA v1.0](https://lusor.ai/cla) (comment `@cla-bot check` if the check does not refresh)
- [ ] Zero third-party dependencies, zero `std.Unsafe`, zero C FFI, and zero Blood TLS/crypto introduced
- [ ] No secrets, device tokens, personal data, or security bypasses included
- [ ] No em dashes or en dashes in documentation, changelogs, or user-facing copy
