# Electrical Wiring

Editor-only tools, shown in Logic > Electrical. They follow existing wires,
not live current, and never connect internally through a switch or connector.

## Everyday wiring

- **Smart Source (F6):** connect a new node to the existing grid's anchor instead
  of extending a daisy chain. Both drag directions are supported.
- **Grid Anchors (F7):** choose an exact port manually. Two switch terminals are
  separate ports. Manual anchors take priority over automatic candidates.
- **Prevent Cross-Grid Connections:** block different anchors, mixed grids and
  unreadable networks. Turn it off explicitly for intentional grid joins.
- **Source Lock (F8):** reuse one source for repeated wiring. Up to 16 named slots
  have Set/Replace, Use/Deactivate, Clear and Remove controls; only one is active.

Dragging an existing direct link between its actual endpoints can still remove
it. Smart Source does not automatically rewrite a pre-existing network.

Electrical Wiring > Settings controls automatic anchors. Require one unique candidate
in the first enabled tier: breakers/relays, electrical connectors, generators,
then opt-in batteries. Distance never breaks an automatic tie. Select a manual
anchor to resolve ambiguity. Save Config persists preferences, not anchor block
references or Source Lock slots/names in vehicle XML.

## Cleanup and bulk rewiring

**Remove Redundant Connections** applies to each grid with exactly one resolved
manual or automatic anchor. Both endpoints must already be directly connected to
that anchor. Anchor links, unanchored or ambiguous grids and unverified endpoints
are skipped. It no longer depends on nodes previously hovered by the player.

**Rewire Grid to Anchor:** save a test vehicle, attach a unique anchor, press the
button and select one node in the grid. With Connection History available, the
verified plan applies on the next editor refresh as one Undo step. With history
off or unavailable, an irreversible-edit warning and Confirm/Cancel preview are
shown; Confirm applies directly without asking for another grid click.
Anchor--B, A--B, B--C becomes Anchor--A, Anchor--B, Anchor--C. Other grids and
non-electrical records are preserved. Ambiguous anchors, unsupported ports,
changed previews and selected grids over 512 ports are refused.

**Connection History** replaces the former one-step grid-rewire Undo. It records
ordinary vehicle Logic wiring (including ropes), Smart Source, cleanup and bulk
rewiring in one bounded Undo/Redo timeline. Use its buttons, Ctrl+Z / Ctrl+Y, or
Ctrl+Shift+Z for Redo. Finish the current drag first. An idle Source Lock may
remain enabled and keeps its pinned source or active slot after Undo/Redo.

Switching Logic subtabs preserves history. Leaving Logic, structural/block edits,
unrecorded wiring edits, changing vehicles/editors, or Eject clears it. A new edit
after Undo discards the previous Redo branch. Cancelling a preview changes no
wires and preserves valid history. See [Connection History](connection-history.md)
for limits, native input integration and validation details.

Our buttons and automatic-anchor checkboxes show detailed help on hover, including
disabled history buttons. Counts, source identities, previews and safety warnings
remain visible. The Settings tab is the only settings entry; there is no duplicate
Settings shortcut button.

## Safety, diagnostics and testing

Layout evidence is from Windows x64 Stormworks 1.15.20, Steam build 24749959.
Automatic discovery and bulk editing check native-code fingerprints and refuse
unknown layouts. This does not guarantee crash-free injection or ejection.

Bulk writes run on the editor update thread and reuse the existing connection
buffer. Writes are read back; failures attempt restoration before native count
notifications. Failed recovery explicitly warns not to overwrite the original
saved vehicle. Reload the saved test rig in that case. This is not crash recovery
or persistent history. Snapshots are bounded at 32768 records. Bulk grid rewiring
requires verified static electrical ports; general history additionally resolves
the verified dynamic microcontroller port layout. Unknown layouts are refused.

Normal builds do not create electrical diagnostic logs. Opt in locally with
`cargo build --release --features electrical-dev-log`. This appends
`swQolSuite-dev.log` beside the game executable. Logs stay local and may contain
component positions and process addresses; review them before sharing.

Run `cargo test --all-targets --locked`, then repeat with
`--features electrical-dev-log`. Tests use synthetic component memory and fake
connection buffers, not real vehicles. Runtime acceptance must also cover
F6/F7/F8, subtab visibility, both drag directions, manual/automatic priorities,
cross-grid blocking, direct removal, cleanup, preview/cancel/confirm, exact Undo/Redo,
refusal after unrecorded edits, history lifetime, rotated components and both switch
terminals. Verify electrical behavior, not just the displayed lines.

The upstream SWRIPE property editor and its F3 shortcut are preserved. Test
coexistence and clean ejection separately; electrical unit tests do not prove
unrelated hooks are safe.
