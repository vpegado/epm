# Samsung Easy Printer Manager protocol

Recovered by decompiling `EasyPrinterManagerV2.exe` (.NET) from
`WIN_EPM_V2.00.01.36.exe`. "Confirmed" means observed on an M2020 Series printer,
firmware V3.00.01.10. "From code" means read in the decompiled source only.

## Reading (confirmed, no login)

| What | Where |
|---|---|
| Settings, with types, ranges, defaults, dependencies | `GET /ids/ids.xml` |
| Capabilities | `GET /ids/cap.xml` |
| Status code table | `GET /SmartPanel/sm.xml` |
| Toner detail (JavaScript object, not valid JSON) | `GET /sws/app/information/supplies/supplies.json` |
| Current status, 8 bytes | SNMP `1.3.6.1.4.1.236.11.5.1.1.9.15.0`, community `public` |

Status bytes: 1-3 identify the state, 4 is black toner percent (5-7 are colours).
Look up bytes 1-3 in `sm.xml`, then bytes 1-2. Entries whose `Mask` has two `FF`
use the two-byte key. Example: `01 01 03 FF 58` is Sleeping, toner 88%.

`Dependencies` in `ids.xml` says when a setting is active: `Enable` needs its
condition to hold, `Disable` needs it not to.

## Writing (saving a setting and pressing a button confirmed)

`POST /IDS/StoreIDS.cgi`, HTTP authentication if the printer answers 401 (the M2020 does).
Multipart, boundary `-------------EPM`, one part named `EPM` with an empty filename and
type `application/octet-stream`. The content is a flat list of the changed settings:

```xml
<?xml version="1.0" encoding="UTF-8" ?><root>
  <IDSInfo>
    <PowerSave CURRENT="5" />
  </IDSInfo>
</root>
```

COMBOBOX and CHECKBOX values are the child element name (`TonerLowAlert_On`), others are
the literal value. Buttons are sent as `CURRENT="PRESSED"`.

## USB device settings (from code; not implemented in epm)

Bulk commands are 10 bytes; lengths are 32-bit big-endian at offset 6.

| Command | Bytes |
|---|---|
| Get settings size / data | `1B 24 F5 00 ...` / `1B 24 F5 01 ...` |
| Save settings | `1B 24 F5 02 00 00 <length>` then the XML, without multipart |
| Get capabilities size / data | `1B 24 F4 00 ...` / `1B 24 F4 01 ...` |

The save reply is 10 bytes, starting `1B 24`, with byte 9 non-zero on success.
Status is a vendor control request: request 2, value 0, index 0.

## USB Wi-Fi setup (from `SSWSP.dll` in Easy Wireless Setup 3.70.18; scanning and joining a WPA2 network with DHCP confirmed on the M2020)

The printer supports it if its extended command list (SNMP
`1.3.6.1.4.1.236.11.5.11.53.33.4.1.2.1.1`) contains `WSP` or `EPMWSP`. The M2020 has both
(confirmed). With `EPMWSP` the second byte is `24`; older printers use `23` (not implemented).

Read: send `1B 24 <cmd> <sub> 00 00 00 00`. Sub 0 returns 8 bytes: the first three echoed, and
the size as 32-bit big-endian at offset 4. Sub 1 returns the XML itself.

| Cmd | Meaning |
|---|---|
| `F0` | Current settings; `CAPABILITIES` may list `quickscan`, `errorcode` |
| `F1` | Scan for networks. Sub 0 starts it. With `quickscan`, poll `F3`, then use sub 2 for the size |
| `F2` | Write settings |
| `F3` | Link status: `LINK_STATUS`, `LINK_STATUS_ADV`, `ERROR_CODE` |
| `F6` / `F7` / `F9` | WPS button: start / cancel / status (not implemented) |
| `F8` | Write Wi-Fi Direct settings (not implemented) |

Write: `1B 24 F2 <24-bit big-endian length> <XML>`. The reply is 8 bytes; success is
byte 5 >= 2 and byte 7 == 0.

XML is `<ROOT><PRINTERSETTINGSINFO><INFORMATION>` holding `<NAME current="value"/>` elements.
A scan has one `INFORMATION` with the count, then one per network. The first network is the
printer itself (`portthru`, sent back with `SELF` = `ON`). On the M2020 the list can still be
incomplete when the status becomes `Scanned`, and `ERROR_CODE` can be `Unknown` while connected.
To join, send back the network's `SSID`, `SELF`, `OPMODE`, `CHANNEL`, `ENCRYPTION`, `SECURITY`,
then `WPA_KEY` (or `AUTH` = `Open System`), then `IPSETTINGTYPE` (`DHCP` or `Static`, the
latter with `IPADDRESS`, `SUBNET`, `GATEWAY`).

## Set IP by MAC (from `SetIp.exe` 1.05.08; tested only against a simulator)

UDP broadcast to port 6000. The M2020 does not report the port closed, but it did not
answer a unicast search. There is no authentication.

| Packet | Layout |
|---|---|
| Set, 19 bytes | `01`, IP, mask, gateway, MAC |
| Acknowledgement, 19 bytes | `02`, ..., MAC at offset 13 |
| Search, 65 bytes | `03 00 00 F0 AF FF FF`, zeros |
| Search reply, 65 bytes | `04`, 6-byte magic, name (offset 7), MAC (47), IP (53), mask (57), gateway (61) |
