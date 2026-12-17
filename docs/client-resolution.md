# The resolution a client asks for: what hyperMAC does, and what a client has to do

For whoever adds a resolution setting to kRDPclient (2026-12-08). The hyperMAC side is in
`macrdp/src/vdisplay.rs` (`shape`, `choose`, `fit`), `macrdp/src/display.rs`
(`request_initial_size`) and `macrdp/src/lib.rs` (`set_desktop_size_chooser`,
`with_honor_client_desktop_size`).

**Status**: the hyperMAC side is written, built and unit-tested (`shape`). No display of a size
other than 1920×1080 and 1920×1200 has been made with it yet: sizes beyond those two are untried
on a real Mac.

## What the client does

Nothing new on the wire. The client says the size it wants where RDP always had it: **Client Core
Data, `desktopWidth` and `desktopHeight`**, in the connection's first exchange. kRDPclient sends
its window's or monitor's size there today (`src/target.rs`, `with_desktop_width` /
`with_desktop_height`). A resolution setting only has to put the user's numbers there instead.

Then the client must **take the session's size from the server** (the bitmap capability of Demand
Active, as for any RDP server), not assume it got what it asked for. See "When the answer is
another size" below.

There is no flag for "the user chose this" as against "this is my window": hyperMAC treats both the
same way.

## What hyperMAC does with it

With the switch "fit" on (the app's settings; off by default) and no monitor connected to the Mac,
a login puts a virtual display in place of the Mac's own, of the size asked for:

- within **800×600 … 3840×2160**: a smaller or larger number is brought to the nearest limit, each
  of width and height by itself (5120×1440 becomes 3840×1440);
- in **even numbers**: an odd width or height goes down by one (1521×905 becomes 1520×904);
- 0 in either becomes 1920×1080.

The session is negotiated at that size from the start: no resize follows the login.

The same happens with "fit" off on a MacBook whose lid is shut, when "Stay awake with the lid shut"
is on (`macrdp/src/lid.rs`) and no monitor is connected: its own display shows nothing then. A session
that is on that display as the lid is shut goes on with the virtual display (or the monitor), told by
a resize; the size stays what it was, where the limits allow. The connection stays up.
As the lid is opened again the virtual display goes, and a session on it moves to the MacBook's own
display, at that display's size, with another resize.

The display is 1x, not HiDPI: 3840×2160 is a 4K desktop with small text, not a sharp 1920×1080.

## When the answer is another size

The client gets a size it did not ask for, and has to show it (scaled or with bars, as it does
for any server), when:

- **"fit" is off** (the default): the display as it is. On a Mac without a monitor that is
  1920×1080.
- **A monitor is connected to the Mac**: that monitor's size. No virtual display is made.
- **Another session is connected**: the display has the size the first one asked for, and keeps
  it until every session has gone. The next login after that chooses again.
- **The size was outside the limits or odd**: see above.
- **The system makes no virtual display** (the class is CoreGraphics' own but not public): the
  display as it is.

In the first four the session is negotiated at the real size at once. Should the display turn out
another size than the one negotiated (the virtual display did not come), the server says so with a
resize before the first picture (Deactivate All, then Demand Active again): the client has to
follow a resize at any time anyway, since 1.6.3 one also comes when somebody changes the
resolution on the Mac under the session.

Nothing in `/v1` says whether "fit" is on or what the limits are. A client that wants to grey its
setting out for a Mac where it will have no effect cannot know today; say so if that is wanted and
it gets a field.

## Not done

- **Another size in the middle of a session** (Display Control, the client's window resized): the
  Mac's own desktop does not answer it. Reconnect to get another size.
- A virtual machine's console is not touched by any of this: its size is the guest's.

## Suggested setting on the client

Per host, for a hyperMAC's own desktop: "the window's size" (today's behaviour) or a fixed size
from a list (1920×1080, 1920×1200, 2560×1440, 2560×1600, 3840×2160) or typed. The numbers go into
Client Core Data as they are; hyperMAC does the rounding and the limits, so the client need not
repeat them.
