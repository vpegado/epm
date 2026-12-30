# epm

Manage a Samsung M2020 series printer from Linux, without Windows or Wine.

`epm` replaces the parts of three Samsung Windows programs that this printer uses:

- **Easy Printer Manager:** status, toner level, settings, and printing reports
- **Easy Wireless Setup:** connecting the printer to Wi-Fi over USB
- **SetIP:** giving a printer an IP address by its MAC address

It only manages the printer. To print, set up a queue in CUPS as usual.

## Install

Download a static Linux binary from the [releases page](https://github.com/vpegado/epm/releases),
unpack it, and put `epm` somewhere on your `PATH`. Pick `x86_64` for an Intel or AMD computer, or
`aarch64` for 64-bit ARM, such as a Raspberry Pi with a 64-bit system.

To build it yourself, you need a recent [Rust toolchain](https://rustup.rs) (developed with 1.100).

```
cargo install --path .
```

This installs `epm` to `~/.cargo/bin`.

## Full-screen mode

```
epm tui
```

![Recording of epm tui: viewing the status, changing two settings, and saving them](docs/tui.gif)

This shows the status, every setting and action, and Wi-Fi setup in one place. Move with the arrow
keys and press Enter to change something. With the mouse, click a tab to open it, and click a row
twice to change it. Changes are only sent once you press `s`, review them and
confirm. The keys are listed at the bottom.

To select text with the mouse, hold Shift, as in most programs of this kind.

It does everything below except `setip` and joining Wi-Fi with a static address.

## Connect the printer to Wi-Fi

Connect the printer by USB, then:

```
epm wifi-scan                 # networks the printer can see
epm wifi-join "MyNetwork"     # asks for the password, waits until connected
epm discover                  # find the printer's address
```

This uses DHCP unless you add `--ip`, `--mask` and `--gateway`. The M2020 only has 2.4 GHz
Wi-Fi. WEP, enterprise and hidden networks are not supported.

## Everyday use

```
epm status                    # state, toner, page count
epm list                      # every setting and action
epm get PowerSave             # one setting, with its allowed values
epm set PowerSave=5           # shows the change, asks, saves, reads it back
epm set -n PowerSave=5        # dry run
epm defaults Layout           # factory values for one tab
epm press PrintConfigurationPage
```

`epm` finds the printer by itself. If it can't, or you have several, use `--host ADDRESS`.

| Environment variable | Meaning |
|---|---|
| `EPM_HOST` | Printer address |
| `EPM_PASSWORD` | Web admin password; without it, `epm` asks |
| `EPM_WIFI_KEY` | Wi-Fi password for `wifi-join`; without it, `epm` asks |

## Set an address by MAC

The printer must already be on the network:

```
epm setip 00:11:22:33:44:55 192.168.1.60 255.255.255.0 192.168.1.1
```

## Troubleshooting

- **No USB printer found:** if `/dev/usb/lp0` is missing, run `sudo modprobe usblp`.
- **No permission to open the USB printer:** use `sudo`, or join the group that owns
  `/dev/usb/lp0` (often `lp`).
- **`discover` finds nothing:** a firewall may be dropping the replies. Installing Avahi
  (`avahi-browse`) usually helps; otherwise use `--host`.

## Security

The printer's web login travels over unencrypted HTTP, so don't reuse a password from elsewhere,
and change the factory one.

## What has been tested

On a real M2020 with firmware V3.00.01.10:

| Feature | Tested on the printer |
|---|---|
| `status`, `list`, `get`, `discover` | Yes |
| `set` | Yes |
| `wifi-scan`, `wifi-join` (WPA2 with DHCP) | Yes |
| `tui`: status, browsing settings, Wi-Fi scan | Yes |
| `tui`: saving and actions | No, simulator only |
| `tui`: joining Wi-Fi | No; it uses the same code as `wifi-join` |
| `press` | Only in an earlier Python version |
| `wifi-join` with an open network or static address | No, simulator only |
| `defaults` | No, dry run only |
| `setip` | No, simulator only; the M2020 may not support it |

Other Samsung models may work but have not been tried.

## Development

```
cargo test                    # uses simulators, never a real printer
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for commit and version rules, and
[CHANGELOG.md](CHANGELOG.md) for what changed.

[PROTOCOL.md](PROTOCOL.md) describes the protocols. They were worked out by reverse engineering
the Windows programs, solely to make the printer work with Linux. No Samsung code is included.

## Licence

[MIT](LICENSE). This is an unofficial project, not affiliated with or endorsed by Samsung
or HP. Samsung is a trademark of its owner, used here only to say which printers this works with.
