use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::rc::Rc;

use crate::ast::interner::{Interner, Resolved, Symbol};
use crate::ast::{NodeId, NodeIdAllocator};
use crate::diagnostics::{Diagnostic, Diagnostics};
#[cfg(test)]
use crate::driver::source::FileOrigin;
use crate::driver::source::{SrcFile, SrcMap, SrcSpan};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PointerWidth {
    Bits32,
    Bits64,
}

impl PointerWidth {
    pub fn host() -> Self {
        match usize::BITS {
            32 => PointerWidth::Bits32,
            64 => PointerWidth::Bits64,
            _ => panic!("unsupported pointer width: {}", usize::BITS),
        }
    }

    pub fn bits(self) -> u32 {
        match self {
            PointerWidth::Bits32 => 32,
            PointerWidth::Bits64 => 64,
        }
    }

    pub fn bytes(self) -> u64 {
        u64::from(self.bits() / 8)
    }
}

impl Default for PointerWidth {
    fn default() -> Self {
        PointerWidth::host()
    }
}

pub struct Session {
    sources: RefCell<SrcMap>,
    interner: RefCell<Interner>,
    diagnostics: RefCell<Diagnostics>,
    pointer_width: PointerWidth,
    node_ids: NodeIdAllocator,
}

impl Default for Session {
    fn default() -> Self {
        Session::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Session {
            sources: RefCell::new(SrcMap::new()),
            interner: RefCell::new(Interner::new()),
            diagnostics: RefCell::new(Diagnostics::new()),
            pointer_width: PointerWidth::host(),
            node_ids: NodeIdAllocator::new(),
        }
    }

    pub fn pointer_width(&self) -> PointerWidth {
        self.pointer_width
    }

    pub fn next_node_id(&self) -> NodeId {
        self.node_ids.next()
    }

    // ---------------------------------------------------------------
    // Source map
    // ---------------------------------------------------------------

    /// Registers a new source file, returning the global offset its content starts at.
    #[cfg(test)]
    pub fn add_file(&self, name: String, content: Vec<char>, origin: FileOrigin) -> usize {
        self.sources.borrow_mut().add_file(name, content, origin)
    }

    /// Returns every registered file, in the order it was added.
    pub fn files(&self) -> Vec<Rc<SrcFile>> {
        self.sources.borrow().files()
    }

    /// Returns the file whose global offset range contains `offset`.
    pub fn file_containing(&self, offset: usize) -> Option<Rc<SrcFile>> {
        self.sources.borrow().file_containing(offset)
    }

    /// Returns the source text covered by `span` as an owned `String`.
    pub fn text_of(&self, span: SrcSpan) -> Option<String> {
        self.sources.borrow().text_of(span)
    }

    /// Recursively finds all `.phi` files under `root` and registers them.
    pub fn collect(&self, root: &Path) -> io::Result<()> {
        crate::driver::source::collect(&mut self.sources.borrow_mut(), root)
    }

    /// Registers every core library file, returning exactly the files this call registered.
    pub fn collect_core(&self) -> Vec<Rc<SrcFile>> {
        crate::driver::source::collect_core(&mut self.sources.borrow_mut())
    }

    /// Registers every standard library file, returning exactly the files this call registered.
    pub fn collect_std(&self) -> Vec<Rc<SrcFile>> {
        crate::driver::source::collect_std(&mut self.sources.borrow_mut())
    }

    // ---------------------------------------------------------------
    // Interner
    // ---------------------------------------------------------------

    /// Interns `text`, returning its [`Symbol`] handle.
    pub fn intern(&self, text: &str) -> Symbol {
        self.interner.borrow_mut().intern(text)
    }

    /// Resolves `symbol` back to the text it was interned from.
    pub fn resolve(&self, symbol: Symbol) -> Resolved {
        self.interner.borrow().resolve(symbol)
    }

    #[cfg(test)]
    pub fn clear_interner(&self) {
        self.interner.borrow_mut().clear();
    }

    #[cfg(test)]
    pub fn clear_sources(&self) {
        self.sources.borrow_mut().clear();
    }

    // ---------------------------------------------------------------
    // Diagnostics
    // ---------------------------------------------------------------

    /// Records `diagnostic`. It isn't rendered until [`Session::report`] is called.
    pub fn emit(&self, diagnostic: Diagnostic) {
        self.diagnostics.borrow_mut().emit(diagnostic);
    }

    /// Records an error-severity diagnostic.
    pub fn error(&self, message: impl Into<String>, span: SrcSpan) {
        self.diagnostics.borrow_mut().error(message, span);
    }

    /// Returns every diagnostic recorded so far, in the order it was recorded.
    #[cfg(test)]
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics.borrow().diagnostics()
    }

    /// Returns just the message text of every diagnostic recorded so far.
    #[cfg(test)]
    pub fn messages(&self) -> Vec<String> {
        self.diagnostics.borrow().messages()
    }

    /// Discards every diagnostic collected so far.
    #[cfg(test)]
    pub fn clear_diagnostics(&self) {
        self.diagnostics.borrow_mut().clear();
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics.borrow().has_errors()
    }

    /// Renders every diagnostic collected so far to stderr in source order, takes them out of the
    /// collection, and returns whether any of them was error-severity.
    pub fn report(&self) -> bool {
        self.diagnostics.borrow_mut().report(&self.sources.borrow())
    }
}
