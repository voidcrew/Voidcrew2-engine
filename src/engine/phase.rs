//! VM ownership and the borrow guards used at a frozen-world boundary.
use std::cell::{BorrowError, BorrowMutError, Ref, RefCell, RefMut};
use std::marker::PhantomData;
use std::rc::Rc;
use std::thread::{self, ThreadId};

use crate::runtime::WorldState;

pub(crate) struct VmOnly<T> {
    value: T,
    owner: ThreadId,
    // Destruction, including dropping an Rc inside T, belongs to the owner.
    local: PhantomData<Rc<()>>,
}

// SAFETY: the only shared entry checks the creating thread before accessing T.
// WorldOwner has a private constructor and is neither Send nor Sync. Its direct
// VM projection therefore carries the same proof without a hot-path check.
// During freeze only immutable, Sync projections of exclusively reserved cells
// cross threads. Their guards and every Rc stay on the owner until readers join.
unsafe impl<T> Sync for VmOnly<T> {}

impl<T> VmOnly<T> {
    fn new(value: T) -> Self {
        Self { value, owner: thread::current().id(), local: PhantomData }
    }

    pub(crate) fn get(&self) -> &T {
        assert_eq!(self.owner, thread::current().id(), "world belongs to another VM thread");
        &self.value
    }
}

/// A World is shareable by reference. Its serial API checks thread affinity.
pub(crate) struct World {
    state: VmOnly<WorldState>,
    // Accessed only after checking the owner. Kept inside VmOnly for that reason.
    open: VmOnly<std::cell::Cell<bool>>,
}

/// The single Rc carried by frames owns this inline projection. Neither this
/// type nor a reference to it can cross threads.
pub(crate) struct WorldOwner {
    world: World,
    local: PhantomData<Rc<()>>,
}

impl WorldOwner {
    pub(crate) fn new(state: WorldState) -> Rc<Self> {
        Rc::new(Self {
            world: World { state: VmOnly::new(state), open: VmOnly::new(false.into()) },
            local: PhantomData,
        })
    }

    pub(crate) fn shared(&self) -> &World { &self.world }
}

impl std::ops::Deref for WorldOwner {
    type Target = WorldState;
    #[inline]
    fn deref(&self) -> &WorldState {
        #[cfg(feature = "checked-phase")]
        {
            assert!(!self.world.open.get().get(), "serial world access in a frozen window");
            return self.world.state.get();
        }
        #[cfg(not(feature = "checked-phase"))]
        &self.world.state.value
    }
}

impl std::ops::DerefMut for WorldOwner {
    fn deref_mut(&mut self) -> &mut WorldState { &mut self.world.state.value }
}

/// The constructor and close operation are private. A callback only borrows
/// this capability. The byte gives each live token a distinct address.
pub(crate) struct FrozenToken {
    _identity: u8,
    #[cfg(feature = "checked-phase")]
    open: std::sync::atomic::AtomicBool,
}

impl FrozenToken {
    #[inline]
    pub(crate) fn check(&self) {
        #[cfg(feature = "checked-phase")]
        assert!(self.open.load(std::sync::atomic::Ordering::Relaxed), "closed frozen window");
    }
}

impl World {
    pub(super) fn window<R>(&self, f: impl FnOnce(&WorldState, &FrozenToken) -> R) -> R {
        let state = self.state.get();
        let open = self.open.get();
        assert!(!open.replace(true), "nested world freeze");
        struct Window<'a>(&'a std::cell::Cell<bool>, FrozenToken);
        impl Drop for Window<'_> {
            fn drop(&mut self) {
                #[cfg(feature = "checked-phase")]
                self.1.open.store(false, std::sync::atomic::Ordering::Relaxed);
                self.0.set(false);
            }
        }
        let window = Window(open, FrozenToken {
            _identity: 0,
            #[cfg(feature = "checked-phase")]
            open: true.into(),
        });
        f(state, &window.1)
    }
}

/// The serial representation is one RefCell in a standard build. Only frozen
/// guards project references into a worker view. No raw pointer escape hatch.
pub(crate) struct PhaseCell<T> {
    inner: RefCell<T>,
    #[cfg(feature = "checked-phase")]
    owner: ThreadId,
    #[cfg(feature = "checked-phase")]
    reserved: std::cell::Cell<bool>,
}

impl<T: Default> Default for PhaseCell<T> {
    fn default() -> Self { Self::new(T::default()) }
}

impl<T> PhaseCell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: RefCell::new(value),
            #[cfg(feature = "checked-phase")]
            owner: thread::current().id(),
            #[cfg(feature = "checked-phase")]
            reserved: false.into(),
        }
    }
    #[inline]
    fn serial(&self) {
        #[cfg(feature = "checked-phase")]
        {
            assert_eq!(self.owner, thread::current().id(), "phase cell belongs to another thread");
            assert!(!self.reserved.get(), "serial access to frozen cell");
        }
    }
    #[inline]
    pub(crate) fn borrow(&self) -> Ref<'_, T> {
        self.serial();
        self.inner.borrow()
    }
    #[inline]
    pub(crate) fn borrow_mut(&self) -> RefMut<'_, T> {
        self.serial();
        self.inner.borrow_mut()
    }
    #[inline]
    pub(crate) fn try_borrow(&self) -> Result<Ref<'_, T>, BorrowError> {
        self.serial();
        self.inner.try_borrow()
    }
    #[inline]
    pub(crate) fn try_borrow_mut(&self) -> Result<RefMut<'_, T>, BorrowMutError> {
        self.serial();
        self.inner.try_borrow_mut()
    }
    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.serial();
        self.inner.get_mut()
    }
    #[inline]
    pub(crate) fn replace(&self, value: T) -> T {
        self.serial();
        self.inner.replace(value)
    }

    pub(crate) fn reserve<'a>(&'a self, window: &'a FrozenToken) -> FrozenCell<'a, T> {
        let value = self.try_borrow_mut().expect("live VM borrow at world freeze");
        #[cfg(feature = "checked-phase")]
        self.reserved.set(true);
        FrozenCell {
            value, window,
            #[cfg(feature = "checked-phase")]
            reserved: &self.reserved,
        }
    }
}

pub(crate) struct FrozenCell<'a, T> {
    value: RefMut<'a, T>,
    window: &'a FrozenToken,
    #[cfg(feature = "checked-phase")]
    reserved: &'a std::cell::Cell<bool>,
}

impl<T> FrozenCell<'_, T> {
    /// Read the reserved phase cell without touching its borrow flag. The guard
    /// ties the projection to this exact cell and prevents a serial alias write.
    pub(crate) fn read<'a>(&'a self, token: &'a FrozenToken) -> &'a T {
        assert!(std::ptr::eq(token, self.window), "token from another window");
        token.check();
        &self.value
    }
}

#[cfg(feature = "checked-phase")]
impl<T> Drop for FrozenCell<'_, T> {
    fn drop(&mut self) { self.reserved.set(false); }
}
