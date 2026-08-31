# Vehicle Logic Connection History

## Behavior

In **Experimental**, enable **Connection History** to reveal its compact controls:
one row of Undo, Redo and Clear History buttons, followed by Undo/Redo counts.
Shortcut help and the latest routine status are available on hover; safety refusals
remain visible. Disabling the checkbox hides the controls AND stops recording,
clears temporary history and restores native block Undo/Redo. A recovery-failure
warning remains visible even if the checkbox is disabled. The saved config key
`connection_history.enabled` and its defaults are unchanged.

One shared timeline records completed vehicle-Logic edits, not only electrical
bulk actions. Additions, deletions, source replacement, ropes, Smart Source,
redundant cleanup and grid rewiring use the same Undo/Redo buttons.

- Ctrl+Z undoes; Ctrl+Y or Ctrl+Shift+Z redoes, while in vehicle Logic mode.
- The native vehicle Undo/Redo dispatchers are routed to connection history in
  Logic mode. Their enabled states use the connection counts, not the unrelated
  block-history counts. Elsewhere they retain native block-history behavior.
- Overlay buttons and shortcuts enqueue one action for the next native editor
  refresh. They do not wait for another click on the vehicle, and do not write
  game data from the overlay renderer. Refresh must run on the same thread as
  observed Logic input; a mismatch refuses the action with an explanation.
- Input is not intercepted for active text editing. A held shortcut is latched
  until release; queued requests are bounded and tied to editor/vehicle identity.
  Changed history cancels a queued action. Requests older than two seconds expire
  instead of unexpectedly executing after an editor pause.
- Ordinary wiring after Undo drops the old Redo branch. No-op gestures do not.
- Switching Logic subtabs preserves history. Leaving Logic, native structural
  history changes, unrecorded wire edits, changing vehicles/editors and Eject
  clear history. Earlier edits from before injection cannot be recovered.
- A live wire drag prevents restoration. Finish or cancel the drag first. An
  idle Source Lock can remain enabled; Undo/Redo preserves its pinned source and
  active slot while clearing only the game's stale temporary drag pointer.
- Switching off Connection History clears this timeline and restores
  native Undo/Redo; Reset to Vanilla also disables it. Save Config persists only
  the enable preference, never saved wire history.
- Maximum 64 steps, approximately 64 MiB of stored entries, and 32768 connection
  records per snapshot. Buffers already allocated by the game are reused; the mod
  refuses insufficient capacity instead of allocating a game-owned buffer.

This concerns the vehicle editor's external Logic connections, including ports
on placed microcontrollers. It does not add history inside the microcontroller's
separate internal programming editor, nor record block placement or XML editing.
History is temporary, not written to vehicle XML and not crash recovery.

## Restoration safety

Keep all 48 bytes of each connection record, including type, orientation, payload
and padding. Compare the complete current logical record sequence, structural
history stamp and affected port identities before restoring. A ring allocation
or wrap can legitimately change during ordinary wiring; restoration uses the
freshly verified header instead of writing to an old allocation.

Every touched record is read back. Detected failures restore touched bytes in
reverse order; only verified commits notify the native endpoints. Failed recovery
disables further smart modifications/history for this injection and leaves a
persistent warning: do not save over the original, reload a saved test vehicle
and Eject/reinject. Clearing history alone does not dismiss a recovery failure.

Only affected ports receive notifications. Match both coordinate and Logic type,
so an electrical, composite and rope node at one coordinate remain distinct.
Duplicate same-type ports or unknown layouts are refused. Node direction and
metadata, placed component identity, rotation, definition and callback are part
of port validation. Native callbacks receive local port coordinates, the actual
Logic type and a connected/disconnected flag, not a hard-coded electrical type.

## Native evidence

Read-only analysis of Windows x64 Stormworks 1.15.20, Steam build 24749959:

- Vehicle connection ring: vehicle+0x50; stride 0x30; endpoints at 0 and 0x0c;
  type at 0x28. Normal insert paths 0x7f8b10 and 0x7f8c62 copy endpoints/type.
- Normal native add/remove paths call component vtable+0x200 for both endpoints
  with node local position+0x20 and kind+0x34. Rope is kind 8 in shipped component
  definitions; the native kind-8 branch also handles replacement of existing links.
- Picker 0x7f13b0 calls slot 0x120: return zero (0x8fd10) selects definition+0x78;
  return this (0xcb6a0, microprocessor vtable 0xb860d8) selects component+0x2d0.
  Both rings have 0x40-byte nodes. No unknown virtual getter is invoked.
- Port rotation/origin follows the existing checked column-major axis transform.
- Keyboard dispatcher 0x7f2420 takes editor, four opaque arguments, key and state,
  and returns a boolean. Native key IDs 0x2f and 0x2e dispatch Undo/Redo with the
  Ctrl/Shift flags at editor+0xe18/+0xe1a. The text-editor flag is +0x26f0.
- Native Undo 0x809dd0 and Redo 0x809e70 take editor and two opaque arguments;
  they call 0x71af20/0x71af90 with the native history ring at editor+0x370.
  Keyboard interception occurs before disabled native toolbar buttons can suppress
  a connection-only shortcut. Outside Logic, original functions are forwarded.
- Editor vtable 0xb484a0 slot 6 points to the frame routine 0x7d4790. Its call
  at 0x7d47f6 invokes refresh 0x7d45a0(editor), independently of the mouse handler
  at vtable slot 12 (0x7f4d70). Pending actions are now consumed by this refresh.
- Native refresh reads Undo/Redo from editor+0x8a8 -> +0x60 -> +0xe0/+0xe8.
  Their point-button vtable is 0xae68a0; slot 0x128 invokes 0x24a110(button,
  editor+0x448, enabled). The setter updates +0xa0 and hover/visual state.
  A thread-local override changes only those two verified buttons during the
  refresh's original calls. It does NOT disable/re-enable them after refresh,
  which would repeatedly cancel hover/press state. Other buttons are untouched.

With `electrical-dev-log`, `history.request`, `history.execute` and `history.result`
include request ID, origin (`Overlay`, `Shortcut`, `NativeToolbar`), direction,
counts and processing delay/result. `history.toolbar` reports validation and
thread identity. These diagnostics are compiled out of default builds.

Independent code fingerprints and dispatcher relative-call targets gate the new
hooks. No claim of compatibility with other executable layouts is implied.

## Validation

Automated tests use synthetic component memory and fake connection buffers to
cover every Logic kind, multi-step history, branching after Undo, exact metadata
restoration, bounded queues, transactional rollback and changed-context refusal.
They do not access a running game.

Manual acceptance on Stormworks 1.15.20 covered all external Logic types,
mixed-type chronological Undo/Redo, native and overlay controls, the compact UI,
new edits after Undo, vehicle changes, automatic-anchor cleanup, idle Source Lock
and both confirmation paths for grid rewiring. Game updates can invalidate native
layouts; independent fingerprints disable unfamiliar hooks rather than assuming
compatibility.
