use std::{
    collections::HashSet,
    mem::{offset_of, size_of},
    sync::{atomic::Ordering, Mutex, OnceLock},
};

use anyhow::{ensure, Context, Result};
use hudhook::windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};
use memory_rs::{
    generate_aob_pattern,
    internal::{memory::MemoryPattern, memory_region::MemoryRegion},
};
use retour::GenericDetour;
use winapi::um::winnt::{IMAGE_DIRECTORY_ENTRY_EXCEPTION, IMAGE_DOS_HEADER, IMAGE_NT_HEADERS64};

use crate::tweaks::{DetourUntyped, MemoryRegionExt};
use crate::types::{ComponentBase, GameStateEditor};

use super::{call_target, Matrix, SetPlacingComponentFn, PLACEMENT_EDITING_ENABLED};

type Point = [i32; 3];
type EditorKeyFn = unsafe extern "system" fn(usize, usize, usize, usize, usize, i32, i32) -> u8;
type EditorUpdateFn = unsafe extern "system" fn(usize, usize, usize, usize, usize) -> usize;
type RemoveCellsFn = unsafe extern "system" fn(usize, usize);
type InsertCellsFn = unsafe extern "system" fn(usize, usize) -> u8;
type LookupCellFn = unsafe extern "system" fn(usize, *const Point) -> usize;
type PickComponentFn =
    unsafe extern "system" fn(usize, usize, *mut *mut ComponentBase, *mut i32, u8) -> u8;
type GetSettingsFn = unsafe extern "system" fn() -> usize;
type RebuildBodyMeshesFn = unsafe extern "system" fn(usize, usize, u8);
type GetCustomComponentFn = unsafe extern "system" fn(usize) -> usize;

struct Native {
    layout: Layout,
    set_placing: SetPlacingComponentFn,
    key: EditorKeyFn,
    tick: EditorUpdateFn,
    remove: RemoveCellsFn,
    insert: InsertCellsFn,
    lookup: LookupCellFn,
    pick: PickComponentFn,
    settings: GetSettingsFn,
    mesh: RebuildBodyMeshesFn,
}

static GAME: OnceLock<Native> = OnceLock::new();

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Selection {
    editor: usize,
    vehicle: usize,
    body: usize,
    component: usize,
    definition: usize,
    position: Point,
    applied: Matrix,
    pub matrix: Matrix,
    pub error: Option<&'static str>,
}

// The HUD edits a copy. Only the editor thread accesses the component.
static SELECTION: Mutex<Option<Selection>> = Mutex::new(None);

pub(super) fn clear_capture() {
    *SELECTION.lock().unwrap() = None;
}

pub(super) fn snapshot() -> Option<Selection> {
    *SELECTION.lock().unwrap()
}

pub(super) fn edit(selection: Selection, matrix: Matrix) {
    let mut current = SELECTION.lock().unwrap();
    if *current == Some(selection) {
        *current = Some(Selection { matrix, error: None, ..selection });
    }
}

unsafe fn read<T: Copy>(base: usize, offset: usize) -> T {
    ((base + offset) as *const T).read_unaligned()
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ring {
    data: usize,
    capacity: u32,
    start: u32,
    count: u32,
}

impl Ring {
    fn valid(self) -> bool {
        self.data != 0
            && self.start < self.capacity
            && self.count > 0
            && self.count <= self.capacity
    }

    fn entries(self, stride: usize) -> impl Iterator<Item = usize> {
        (0..self.count).map(move |i| {
            self.data + ((self.start as usize + i as usize) % self.capacity as usize) * stride
        })
    }

    unsafe fn contains(self, object: usize) -> bool {
        self.valid()
            && self
                .entries(size_of::<usize>())
                .any(|entry| read::<usize>(entry, 0) == object)
    }
}

unsafe fn capture(editor: usize, input: usize, game: &Native) -> Option<Selection> {
    let vehicle = read::<usize>(editor, game.layout.vehicle);
    if vehicle == 0 {
        return None;
    }

    let mut component = std::ptr::null_mut();
    let mut id = -1;
    // Same pick mode as Ctrl+Click.
    if (game.pick)(editor, input, &mut component, &mut id, 1) == 0 || component.is_null() {
        return None;
    }

    let matrix = (*component).matrix;
    Some(Selection {
        editor,
        vehicle,
        component: component as usize,
        body: read(component as usize, game.layout.body),
        definition: (*component).flip_type as usize,
        position: read(component as usize, game.layout.position),
        applied: matrix,
        matrix,
        error: None,
    })
}

unsafe extern "system" fn editor_key_hook(
    editor: usize,
    input: usize,
    a: usize,
    b: usize,
    c: usize,
    key: i32,
    state: i32,
) -> u8 {
    let game = GAME.get().unwrap();
    if state == 1
        && PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire)
        && input != 0
        && wants_capture(editor, GetKeyState(VK_CONTROL.0 as i32) < 0, key, game)
    {
        let selection = capture(editor, input, game);
        *SELECTION.lock().unwrap() = selection;
        if selection.is_some() {
            return 1;
        }
    }
    (game.key)(editor, input, a, b, c, key, state)
}

unsafe fn wants_capture(editor: usize, ctrl: bool, key: i32, game: &Native) -> bool {
    let ui = read::<usize>(editor, game.layout.ui);
    if !ctrl
        || ui == 0
        || read::<i32>(editor, game.layout.mode) != 0
        || read::<i32>(ui, game.layout.focus) != 1
    {
        return false;
    }

    // Camera Set Origin can be rebound in-game.
    let settings = (game.settings)();
    settings != 0 && key >= 0 && key == read::<i32>(settings, game.layout.origin)
}

unsafe extern "system" fn remove_cells_hook(body: usize, component: usize) {
    // Clear the selection before the editor can reuse the address.
    {
        let mut current = SELECTION.lock().unwrap();
        if current.is_some_and(|selection| selection.component == component) {
            *current = None;
        }
    }
    (GAME.get().unwrap().remove)(body, component);
}

fn cell(position: Point, matrix: Matrix, local: Point) -> Option<Point> {
    let mut result = position;
    for axis in 0..3 {
        for i in 0..3 {
            result[axis] = result[axis].checked_add(local[i].checked_mul(matrix[i * 3 + axis])?)?;
        }
        // The octree stores 256 cells on either side of the origin.
        if !(-256..256).contains(&result[axis]) {
            return None;
        }
    }
    Some(result)
}

unsafe fn component_matches(selection: Selection, game: &Native) -> bool {
    let component = selection.component as *const ComponentBase;
    selection.body != 0
        && selection.definition != 0
        && read::<Ring>(selection.vehicle, 0).contains(selection.body)
        && read::<Ring>(selection.body, game.layout.components).contains(selection.component)
        && read::<usize>(selection.component, game.layout.body) == selection.body
        && (*component).flip_type as usize == selection.definition
        && read::<Point>(selection.component, game.layout.position) == selection.position
        && (*component).matrix == selection.applied
}

unsafe fn apply(selection: Selection, game: &Native) -> Result<(), &'static str> {
    if selection.matrix.iter().any(|v| !(-256..=256).contains(v)) {
        return Err("Matrix values must be between -256 and 256");
    }

    let context = read::<usize>(selection.editor, game.layout.context);
    let flag = read::<usize>(selection.editor, game.layout.flag);
    if context == 0 || flag == 0 {
        return Err("Editor is not ready");
    }

    let vtable = read::<usize>(selection.component, 0);
    let custom: GetCustomComponentFn =
        std::mem::transmute(read::<usize>(vtable, game.layout.custom));
    let instance = custom(selection.component);
    let cells: Ring = if instance == 0 {
        read(selection.definition, game.layout.definition_cells)
    } else {
        read(instance, game.layout.instance_cells)
    };
    if !cells.valid() {
        return Err("Component has no editable cells");
    }

    let mut occupied = HashSet::new();
    for entry in cells.entries(game.layout.stride) {
        let local = read(entry, 0);
        let old = cell(selection.position, selection.applied, local)
            .ok_or("Original cell outside editor grid")?;
        let new =
            cell(selection.position, selection.matrix, local).ok_or("Cell outside editor grid")?;

        let previous = (game.lookup)(selection.body, &old);
        if previous == 0 || read::<usize>(previous, 0) != selection.component {
            return Err("Original component cells changed");
        }

        // insert_cells rejects duplicate coordinates, even for the same component.
        if !occupied.insert(new) {
            return Err("Two cells of this component would occupy the same position");
        }
        let target = (game.lookup)(selection.body, &new);
        if target != 0 && read::<usize>(target, 0) != selection.component {
            return Err("Transform would overlap occupied cells");
        }
    }

    // Remove the old cells through the trampoline to keep the selection.
    let component = selection.component as *mut ComponentBase;
    (game.remove)(selection.body, selection.component);
    (*component).matrix = selection.matrix;
    if (game.insert)(selection.body, selection.component) == 0 {
        // insert_cells already removed the partially inserted cells.
        (*component).matrix = selection.applied;
        if (game.insert)(selection.body, selection.component) == 0 {
            return Err("Cell restore failed. Reload the vehicle before editing.");
        }
        return Err("Editor rejected transform");
    }
    (game.mesh)(selection.vehicle, context, read(flag, 0));
    Ok(())
}

unsafe fn update_selection(editor: usize, selection: Selection, game: &Native) {
    if !PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire)
        || editor != selection.editor
        || read::<i32>(editor, game.layout.mode) != 0
        || read::<usize>(editor, game.layout.vehicle) != selection.vehicle
    {
        clear_capture();
        return;
    }
    if selection.applied == selection.matrix || selection.error.is_some() {
        return;
    }
    if !component_matches(selection, game) {
        clear_capture();
        return;
    }

    // The editor hooks also lock SELECTION.
    let result = apply(selection, game);
    let mut selected = SELECTION.lock().unwrap();
    let Some(current) = selected.as_mut() else {
        return;
    };
    if current.component != selection.component || current.editor != editor {
        return;
    }
    match result {
        Ok(()) => current.applied = selection.matrix,
        Err(error) if current.matrix == selection.matrix => current.error = Some(error),
        Err(_) => {},
    }
}

unsafe extern "system" fn editor_update_hook(
    editor: usize,
    input: usize,
    a: usize,
    b: usize,
    c: usize,
) -> usize {
    let game = GAME.get().unwrap();
    if let Some(selection) = snapshot() {
        update_selection(editor, selection, game);
    }
    (game.tick)(editor, input, a, b, c)
}

type Hook = Box<dyn DetourUntyped + Send + Sync>;

pub(super) struct Capture {
    base: usize,
    size: usize,
    eyedropper: usize,
    set_placing: SetPlacingComponentFn,
    hooks: Vec<Hook>,
    pub requested: bool,
    pub error: Option<anyhow::Error>,
}

impl Capture {
    pub fn new(
        region: &MemoryRegion,
        set_placing: SetPlacingComponentFn,
        eyedropper: usize,
    ) -> Self {
        Self {
            base: region.start_address,
            size: region.size,
            eyedropper,
            set_placing,
            hooks: Vec::new(),
            requested: false,
            error: None,
        }
    }

    pub fn update(&mut self) {
        self.error = if self.requested && PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire) {
            self.enable().err()
        } else {
            self.disable().err()
        };
    }

    fn enable(&mut self) -> Result<()> {
        if self.hooks.is_empty() {
            self.hooks = unsafe { self.create_hooks()? };
        }
        for hook in &mut self.hooks {
            if let Err(error) = hook.enable() {
                self.disable()?;
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn disable(&mut self) -> Result<()> {
        let mut result = Ok(());
        for hook in self.hooks.iter_mut().rev() {
            result = result.and(hook.disable());
        }
        clear_capture();
        result
    }

    unsafe fn create_hooks(&self) -> Result<Vec<Hook>> {
        let bindings = resolve(self.base, self.size, self.eyedropper)?;
        let placing_detour = GenericDetour::new(self.set_placing, set_placing_component_hook)?;
        let key_detour = GenericDetour::new(
            std::mem::transmute::<usize, EditorKeyFn>(bindings.key),
            editor_key_hook,
        )?;
        let update_detour = GenericDetour::new(
            std::mem::transmute::<usize, EditorUpdateFn>(bindings.tick),
            editor_update_hook,
        )?;
        let remove_detour = GenericDetour::new(
            std::mem::transmute::<usize, RemoveCellsFn>(bindings.remove),
            remove_cells_hook,
        )?;

        let game = Native {
            layout: bindings.layout,
            set_placing: std::mem::transmute::<&(), SetPlacingComponentFn>(
                placing_detour.trampoline(),
            ),
            key: std::mem::transmute::<&(), EditorKeyFn>(key_detour.trampoline()),
            tick: std::mem::transmute::<&(), EditorUpdateFn>(update_detour.trampoline()),
            remove: std::mem::transmute::<&(), RemoveCellsFn>(remove_detour.trampoline()),
            insert: std::mem::transmute::<usize, InsertCellsFn>(bindings.insert),
            lookup: std::mem::transmute::<usize, LookupCellFn>(bindings.lookup),
            pick: std::mem::transmute::<usize, PickComponentFn>(bindings.pick),
            settings: std::mem::transmute::<usize, GetSettingsFn>(bindings.settings),
            mesh: std::mem::transmute::<usize, RebuildBodyMeshesFn>(bindings.mesh),
        };
        ensure!(
            GAME.set(game).is_ok(),
            "Component Transform Capture already registered"
        );

        Ok(vec![
            Box::new(placing_detour),
            Box::new(remove_detour),
            Box::new(update_detour),
            Box::new(key_detour),
        ])
    }
}

extern "fastcall" fn set_placing_component_hook(
    editor: *mut GameStateEditor,
    component_type: *mut (),
) {
    clear_capture();
    (GAME.get().unwrap().set_placing)(editor, component_type);
}

#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
struct Layout {
    vehicle: usize,
    body: usize,
    position: usize,
    ui: usize,
    mode: usize,
    focus: usize,
    origin: usize,
    components: usize,
    context: usize,
    flag: usize,
    custom: usize,
    definition_cells: usize,
    instance_cells: usize,
    stride: usize,
}

#[derive(Debug)]
struct Bindings {
    layout: Layout,
    key: usize,
    tick: usize,
    remove: usize,
    insert: usize,
    lookup: usize,
    pick: usize,
    settings: usize,
    mesh: usize,
}

type RuntimeFunction = [u32; 3];

struct Image<'a> {
    base: usize,
    code: &'a [u8],
    functions: &'a [RuntimeFunction],
}

/// # Safety
/// `base` and `size` must describe the loaded game module.
unsafe fn resolve(base: usize, size: usize, eyedropper: usize) -> Result<Bindings> {
    let dos = &*(base as *const IMAGE_DOS_HEADER);
    let pe = dos.e_lfanew as usize;
    ensure!(
        pe < size.saturating_sub(size_of::<IMAGE_NT_HEADERS64>()),
        "Invalid PE header"
    );
    let header = &(*((base + pe) as *const IMAGE_NT_HEADERS64)).OptionalHeader;
    let exception = &header.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXCEPTION as usize];
    let start = header.BaseOfCode as usize;
    let len = header.SizeOfCode as usize;
    let table = exception.VirtualAddress as usize;
    let bytes = exception.Size as usize;
    ensure!(
        start + len <= size && table + bytes <= size && table % 4 == 0 && bytes % 12 == 0,
        "Invalid PE code or unwind table"
    );
    Image {
        base,
        code: std::slice::from_raw_parts((base + start) as *const u8, len),
        functions: std::slice::from_raw_parts((base + table) as *const RuntimeFunction, bytes / 12),
    }
    .resolve(eyedropper)
}

fn scan_pattern<'a>(code: &'a [u8], name: &str, pattern: MemoryPattern) -> Result<&'a [u8]> {
    let region = MemoryRegion::new(code.as_ptr() as usize, code.len(), true)?;
    let address = region
        .scan_aob_single(&pattern)
        .with_context(|| format!("Error finding {name}"))?;
    let offset = address - region.start_address;
    Ok(&code[offset..offset + pattern.size])
}

fn read_u32(bytes: &[u8], index: usize) -> usize {
    u32::from_le_bytes(bytes[index..index + 4].try_into().unwrap()) as usize
}

fn disp8(value: u8) -> Result<usize> {
    ensure!((1..128).contains(&value), "Invalid disp8");
    Ok(value as usize)
}

fn disp32(bytes: &[u8], index: usize) -> Result<usize> {
    let value = read_u32(bytes, index);
    ensure!((1..65536).contains(&value), "Invalid disp32");
    Ok(value)
}

// IMUL reads the matrix, ADD reads the component position.
fn cell_layout(code: &[u8], component: Register) -> Result<(usize, usize)> {
    let mut matrix = Vec::new();
    let mut position = Vec::new();
    let mut stride = None;

    for instruction in Decoder::new(64, code, DecoderOptions::NONE) {
        if instruction.mnemonic() == Mnemonic::Imul
            && instruction.op2_kind() == OpKind::Immediate8to64
        {
            ensure!(stride.is_none(), "Ambiguous cell stride");
            stride = Some(disp8(instruction.immediate8())?);
        }
        if instruction.op1_kind() != OpKind::Memory || instruction.memory_base() != component {
            continue;
        }
        let offset = instruction.memory_displacement64() as usize;
        match instruction.mnemonic() {
            Mnemonic::Imul => matrix.push(offset),
            Mnemonic::Add => position.push(offset),
            _ => {},
        }
    }

    matrix.sort_unstable();
    position.sort_unstable();
    let start = offset_of!(ComponentBase, matrix);
    let offsets = (start..start + size_of::<Matrix>()).step_by(size_of::<i32>());
    ensure!(
        matrix.into_iter().eq(offsets),
        "ComponentBase.matrix does not match the game"
    );

    let &[x, y, z] = position.as_slice() else {
        anyhow::bail!("Invalid component position");
    };
    ensure!(
        z < 128 && x % 4 == 0 && y == x + 4 && z == y + 4,
        "Invalid component position"
    );

    let stride = stride
        .filter(|&size| size >= size_of::<Point>())
        .context("Invalid cell stride")?;
    Ok((x, stride))
}

impl<'a> Image<'a> {
    // Find the enclosing function in .pdata.
    fn function(&self, address: usize, prefix: &[u8], name: &str) -> Result<&'a [u8]> {
        let rva = address.wrapping_sub(self.base);
        let n = self
            .functions
            .partition_point(|entry| entry[0] as usize <= rva);
        let &[start, end, _] = self.functions[..n]
            .last()
            .with_context(|| format!("Missing unwind entry: {name}"))?;
        let offset = self.code.as_ptr() as usize - self.base;
        ensure!(
            start as usize >= offset && rva < end as usize,
            "Invalid function: {name}"
        );
        let bytes = self
            .code
            .get(start as usize - offset..end as usize - offset)
            .context("Function outside code")?;
        ensure!(bytes.starts_with(prefix), "Unexpected prologue: {name}");
        Ok(bytes)
    }

    fn call(&self, site: &[u8], index: usize, prefix: &[u8], name: &str) -> Result<&'a [u8]> {
        let address = call_target(site.as_ptr() as usize, site, index)?;
        let function = self.function(address, prefix, name)?;
        ensure!(
            function.as_ptr() as usize == address,
            "Expected function entry: {name}"
        );
        Ok(function)
    }

    fn resolve(&self, eyedropper: usize) -> Result<Bindings> {
        #[rustfmt::skip]
        let camera_origin_pattern = generate_aob_pattern![
            0x48, 0x8b, 0x87, _, _, _, _, // MOV      RAX,qword ptr [RDI + ui]
            0x83, 0x78, _, 0x01,          // CMP      dword ptr [RAX + focus],1
            0x0f, 0x85, _, _, _, _,       // JNE      _
            0xe8, _, _, _, _,             // CALL     get_settings
            0x39, 0xb0, _, _, _, _,       // CMP      dword ptr [RAX + camera_set_origin],ESI
            0x0f, 0x85, _, _, _, _,       // JNE      _
            0x41, 0x83, 0xff, 0x01,       // CMP      R15D,1
            0x0f, 0x85, _, _, _, _,       // JNE      _
            0x8b, 0x87, _, _, _, _,       // MOV      EAX,dword ptr [RDI + mode]
            0x83, 0xf8, 0x04              // CMP      EAX,4
        ];
        let origin = scan_pattern(self.code, "Camera Set Origin", camera_origin_pattern)?;
        let key = self.function(
            origin.as_ptr() as usize,
            &[0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x56, 0x57],
            "editor key",
        )?;
        let settings = self.call(
            origin,
            17,
            &[
                0x40, 0x53, 0x48, 0x83, 0xec, 0x20, 0xba, 0x04, 0x00, 0x00, 0x00,
            ],
            "settings",
        )?;

        // pick_component is the last direct CALL before the Ctrl+Click injection.
        let handler = self.function(eyedropper, &[], "eyedropper")?;
        let before = &handler[..eyedropper - handler.as_ptr() as usize];
        let pick_call = Decoder::new(64, before, DecoderOptions::NONE)
            .into_iter()
            .filter(|i| i.code() == iced_x86::Code::Call_rel32_64)
            .last()
            .context("Missing pick call")?;
        let pick = self.call(
            before,
            pick_call.ip() as usize,
            &[0x48, 0x8b, 0xc4, 0x55, 0x53, 0x56, 0x57, 0x41, 0x54],
            "pick",
        )?;

        #[rustfmt::skip]
        let rebuild_mesh_pattern = generate_aob_pattern![
            0x48, 0x8d, 0x8e, _, _, _, _, // LEA      RCX,[RSI + vehicle]
            0xe8, _, _, _, _,             // CALL     _
            0x48, 0x8b, 0x8e, _, _, _, _, // MOV      RCX,qword ptr [RSI + flag]
            0x44, 0x0f, 0xb6, 0x01,       // MOVZX    R8D,byte ptr [RCX]
            0x48, 0x8b, 0x56, _,          // MOV      RDX,qword ptr [RSI + context]
            0x48, 0x8b, 0xc8,             // MOV      RCX,RAX
            0xe8, _, _, _, _              // CALL     rebuild_body_meshes
        ];
        let rebuild = scan_pattern(self.code, "editor mesh rebuild", rebuild_mesh_pattern)?;
        let tick = self.function(
            rebuild.as_ptr() as usize,
            &[0x48, 0x8b, 0xc4, 0x55, 0x53, 0x56, 0x57, 0x41, 0x54],
            "editor tick",
        )?;
        let mesh = self.call(
            rebuild,
            30,
            &[0x44, 0x88, 0x44, 0x24, 0x18, 0x48, 0x89, 0x54, 0x24, 0x10],
            "mesh",
        )?;

        #[rustfmt::skip]
        let add_component_pattern = generate_aob_pattern![
            0x48, 0x8b, 0xfa,             // MOV      RDI,RDX
            0x48, 0x8b, 0xf1,             // MOV      RSI,RCX
            0xe8, _, _, _, _,             // CALL     insert_cells
            0x84, 0xc0,                   // TEST     AL,AL
            0x0f, 0x84, _, _, _, _,       // JE       _
            0x48, 0x89, 0x5c, 0x24, _,    // MOV      qword ptr [RSP + _],RBX
            0x48, 0x8d, 0x9e, _, _, _, _, // LEA      RBX,[RSI + components]
            0x48, 0x89, 0x77, _           // MOV      qword ptr [RDI + body],RSI
        ];
        let add = scan_pattern(self.code, "add component", add_component_pattern)?;

        #[rustfmt::skip]
        let remove_component_pattern = generate_aob_pattern![
            0x48, 0x8b, 0xf2,             // MOV      RSI,RDX
            0x48, 0x8b, 0xf9,             // MOV      RDI,RCX
            0xe8, _, _, _, _,             // CALL     remove_cells
            0x44, 0x8b, 0x8f, _, _, _, _, // MOV      R9D,dword ptr [RDI + components.count]
            0x45, 0x33, 0xe4,             // XOR      R12D,R12D
            0x45, 0x32, 0xff              // XOR      R15B,R15B
        ];
        let delete = scan_pattern(self.code, "delete component", remove_component_pattern)?;
        let remove = self.call(
            delete,
            6,
            &[0x48, 0x89, 0x5c, 0x24, 0x10, 0x48, 0x89, 0x6c, 0x24, 0x18],
            "remove cells",
        )?;
        let insert = self.call(
            add,
            6,
            &[0x48, 0x89, 0x54, 0x24, 0x10, 0x48, 0x89, 0x4c, 0x24, 0x08],
            "insert cells",
        )?;

        #[rustfmt::skip]
        let component_cells_pattern = generate_aob_pattern![
            0x4c, 0x8b, 0x72, _,          // MOV      R14,qword ptr [RDX + definition]
            0x48, 0x8b, 0x02,             // MOV      RAX,qword ptr [RDX]
            0x48, 0x8b, 0xca,             // MOV      RCX,RDX
            0xff, 0x90, _, _, _, _,       // CALL     qword ptr [RAX + custom]
            0x48, 0x85, 0xc0,             // TEST     RAX,RAX
            0x48, 0x8d, 0x88, _, _, _, _, // LEA      RCX,[RAX + instance_cells]
            0x75, 0x07,                   // JNE      +0x7
            0x49, 0x8d, 0x8e, _, _, _, _  // LEA      RCX,[R14 + definition_cells]
        ];
        let cells = scan_pattern(insert, "cell source", component_cells_pattern)?;

        let (position, stride) = cell_layout(insert, Register::RBX)?;
        ensure!(
            (position, stride) == cell_layout(remove, Register::RDI)?,
            "Insert and remove disagree on component transform"
        );

        #[rustfmt::skip]
        let lookup_cell_pattern = generate_aob_pattern![
            0x40, 0x53,                      // PUSH     RBX
            0x48, 0x83, 0xec, _,             // SUB      RSP,_
            0xf2, 0x0f, 0x10, 0x02,          // MOVSD    XMM0,qword ptr [RDX]
            0x48, 0x8d, 0x99, _, _, _, _,    // LEA      RBX,[RCX + _]
            0x44, 0x8b, 0x5a, 0x08,          // MOV      R11D,dword ptr [RDX + 8]
            0x48, 0x8d, 0x4b, 0x08           // LEA      RCX,[RBX + 8]
        ];
        let lookup = scan_pattern(self.code, "cell lookup", lookup_cell_pattern)?;
        let function = self.function(lookup.as_ptr() as usize, &[], "cell lookup")?;
        ensure!(
            function.as_ptr() == lookup.as_ptr(),
            "Invalid cell lookup entry"
        );

        let layout = Layout {
            vehicle: disp32(rebuild, 3)?,
            position,
            body: disp8(add[34])?,
            components: disp32(add, 27)?,
            ui: disp32(origin, 3)?,
            focus: disp8(origin[9])?,
            mode: disp32(origin, 46)?,
            origin: disp32(origin, 24)?,
            context: disp8(rebuild[26])?,
            flag: disp32(rebuild, 15)?,
            custom: disp32(cells, 12)?,
            instance_cells: disp32(cells, 22)?,
            definition_cells: disp32(cells, 31)?,
            stride,
        };
        ensure!(
            position + size_of::<Point>() <= layout.body
                && layout.body + size_of::<usize>() <= offset_of!(ComponentBase, matrix)
                && disp8(cells[3])? == offset_of!(ComponentBase, flip_type)
                && layout.components + offset_of!(Ring, count) == read_u32(delete, 14)
                && layout.custom % 8 == 0,
            "Inconsistent component or editor layout"
        );

        Ok(Bindings {
            layout,
            key: key.as_ptr() as usize,
            tick: tick.as_ptr() as usize,
            remove: remove.as_ptr() as usize,
            insert: insert.as_ptr() as usize,
            lookup: lookup.as_ptr() as usize,
            pick: pick.as_ptr() as usize,
            settings: settings.as_ptr() as usize,
            mesh: mesh.as_ptr() as usize,
        })
    }
}

#[cfg(all(test, transform_capture_tests))]
mod tests {
    include!("../../../../SwQol-WorkDir/tests.rs");
}
