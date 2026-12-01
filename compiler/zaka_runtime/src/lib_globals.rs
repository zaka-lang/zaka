//! The globals of a C lib built with `--threads isolated`: each OS thread that
//! calls the lib gets a block of its own for them, which the runtime frees,
//! after the lib drops the values in it, when the OS thread ends.

use std::alloc::Layout;
use std::cell::RefCell;

use zakac_rust_sugars::do_if;
use zakac_rust_sugars::ret_if;

/// The alignment of a block of globals: the widest a global needs.
const ALIGN: usize = 16;

/// The block of the globals of one lib on this OS thread.
struct Globals
{
    /// The address of a static of the lib, which tells the libs apart.
    mark: usize,
    /// The block.
    block: *mut u8,
    /// Its size and alignment.
    form: Layout,
    /// The lib's function that drops the values of its globals.
    drop: extern "C" fn(*mut u8),
}

impl Drop for Globals
{
    fn drop(&mut self)
    {
        (self.drop)(self.block);
        // SAFETY: the block came from `alloc_zeroed` with this form.
        unsafe { std::alloc::dealloc(self.block, self.form) };
    }
}

thread_local! {
    /// The blocks of globals this OS thread holds, one for each lib it called.
    /// Its destructor drops the values of each and frees it when the OS
    /// thread ends; the drop reaches no thread local that has a destructor.
    static BLOCKS: RefCell<Vec<Globals>> = const { RefCell::new(Vec::new()) };
}

/// The block of the globals of a lib on this OS thread, made zeroed on its
/// first use there, when the lib sets them.
///
/// # Arguments
///
/// * `mark` - The address of a static of the lib, which tells the libs apart.
/// * `size` - The size of the block.
/// * `drop` - The lib's function that drops the values of its globals.
/// * `fresh` - Set to 1 when the block is new, so the lib sets its globals.
///
/// # Returns
///
/// The block.
#[unsafe(export_name = stamped!("lib_globals"))]
pub extern "C" fn zk_lib_globals(
    mark: *const u8, size: usize, drop: extern "C" fn(*mut u8), fresh: *mut i32,
) -> *mut u8
{
    let mark = mark as usize;
    let held =
        BLOCKS.with(|b| b.borrow().iter().find(|g| g.mark == mark).map(|g| g.block));
    ret_if!(let Some(block) = held, block);
    let form = Layout::from_size_align(size.max(1), ALIGN).expect("a block of globals");
    // SAFETY: the form has a size above zero.
    let block = unsafe { std::alloc::alloc_zeroed(form) };
    do_if!(block.is_null(), std::alloc::handle_alloc_error(form));
    BLOCKS.with(|b| b.borrow_mut().push(Globals { mark, block, form, drop }));
    // SAFETY: the lib passes the address of a flag of its own.
    unsafe { *fresh = 1 };
    block
}
