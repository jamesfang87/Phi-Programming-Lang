use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Symbol(u32);

impl Symbol {
    pub(crate) fn from_id(id: u32) -> Symbol {
        Symbol(id)
    }

    pub(crate) fn id(self) -> u32 {
        self.0
    }
}

#[derive(Clone)]
pub struct Resolved(Rc<str>);

impl Resolved {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for Resolved {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for Resolved {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for Resolved {
    fn from(text: &str) -> Self {
        Resolved(Rc::from(text))
    }
}

impl PartialEq for Resolved {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Resolved {}

impl PartialOrd for Resolved {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Resolved {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Borrow<str> for Resolved {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for Resolved {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Resolved {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Resolved {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<Resolved> for &str {
    fn eq(&self, other: &Resolved) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<Resolved> for String {
    fn eq(&self, other: &Resolved) -> bool {
        self.as_str() == other.as_str()
    }
}

#[derive(Default)]
pub struct Interner {
    strings: Vec<Rc<str>>,
    lookup: HashMap<Rc<str>, Symbol>,
}

impl Interner {
    pub fn new() -> Self {
        Interner::default()
    }

    pub fn intern(&mut self, text: &str) -> Symbol {
        if let Some(&sym) = self.lookup.get(text) {
            return sym;
        }
        let text: Rc<str> = Rc::from(text);
        let sym = Symbol::from_id(self.strings.len() as u32);
        self.strings.push(Rc::clone(&text));
        self.lookup.insert(text, sym);
        sym
    }

    pub fn resolve(&self, sym: Symbol) -> Resolved {
        Resolved(Rc::clone(&self.strings[sym.id() as usize]))
    }

    pub fn clear(&mut self) {
        self.strings.clear();
        self.lookup.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interning_same_text_returns_same_symbol() {
        let mut interner = Interner::new();
        let a = interner.intern("foo");
        let b = interner.intern("foo");
        assert_eq!(a, b);
    }

    #[test]
    fn interning_different_text_returns_different_symbols() {
        let mut interner = Interner::new();
        let a = interner.intern("foo");
        let b = interner.intern("bar");
        assert_ne!(a, b);
    }

    #[test]
    fn resolve_round_trips() {
        let mut interner = Interner::new();
        let sym = interner.intern("hello");
        assert_eq!(interner.resolve(sym), "hello");
    }
}
