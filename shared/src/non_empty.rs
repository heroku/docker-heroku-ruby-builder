//! A collection guaranteed to contain at least one element

use std::{
    convert::TryFrom,
    fmt::Display,
    ops::{Deref, DerefMut},
};

/// A collection guaranteed to contain at least one element
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NonEmpty<T>(Vec<T>);

impl<T> NonEmpty<T> {
    pub fn new(first: T) -> Self {
        Self(vec![first])
    }

    pub fn push(&mut self, item: T) {
        self.0.push(item);
    }

    pub fn first_mut(&mut self) -> &mut T {
        self.0.first_mut().expect("non-empty")
    }

    pub fn split_first(&self) -> (&T, &[T]) {
        self.0.split_first().expect("non-empty")
    }

    #[allow(dead_code)]
    pub fn first(&self) -> &T {
        self.0.first().expect("non-empty")
    }

    pub fn last(&self) -> &T {
        self.0.last().expect("non-empty")
    }

    pub fn map<U>(self, f: impl FnMut(T) -> U) -> NonEmpty<U> {
        NonEmpty(self.0.into_iter().map(f).collect())
    }
}

impl<T> Deref for NonEmpty<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.0
    }
}

// Safe because it returns an &[T] the inner can be manipulated
// but it's not like a `&mut Vec<T>` where someone could call pop().
impl<T> DerefMut for NonEmpty<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<T> Extend<T> for NonEmpty<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        self.0.extend(iter);
    }
}

impl<T> IntoIterator for NonEmpty<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a NonEmpty<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: PartialEq<U>, U> PartialEq<[U]> for NonEmpty<T> {
    fn eq(&self, other: &[U]) -> bool {
        self.0 == *other
    }
}

impl<T: PartialEq<U>, U, const N: usize> PartialEq<[U; N]> for NonEmpty<T> {
    fn eq(&self, other: &[U; N]) -> bool {
        self.0 == *other
    }
}

#[derive(Debug)]
pub struct NonEmptyError;
impl Display for NonEmptyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot construct a NonEmpty iterator from an empty one")
    }
}

impl<T> TryFrom<Vec<T>> for NonEmpty<T> {
    type Error = NonEmptyError;

    fn try_from(value: Vec<T>) -> Result<Self, Self::Error> {
        if value.is_empty() {
            Err(NonEmptyError)
        } else {
            Ok(NonEmpty(value))
        }
    }
}

/// A collection of one or more items and a summary of the collection
///
/// Can effectively turn a collection of errors into a single error
#[derive(Debug, PartialEq, Eq)]
pub struct Summary<T>(String, NonEmpty<T>);

impl<T> Summary<T> {
    pub fn summary(&self) -> &str {
        &self.0
    }

    pub fn non_empty(&self) -> &NonEmpty<T> {
        &self.1
    }

    pub fn into_inner(self) -> NonEmpty<T> {
        self.1
    }
}

impl<T> std::error::Error for Summary<T> where T: Display + std::fmt::Debug {}

impl<T> Display for Summary<T>
where
    T: Display,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}\n", self.0)?;
        for error in &self.1 {
            let error = error.to_string();
            let mut lines = error.lines();
            writeln!(f, "- {}", lines.next().unwrap_or_default())?;
            for line in lines {
                if line.is_empty() {
                    writeln!(f)?;
                } else {
                    writeln!(f, "  {line}")?;
                }
            }
        }
        writeln!(f)
    }
}

impl<T> NonEmpty<T>
where
    T: Display,
{
    pub fn summary(self, summary: impl Into<String>) -> Summary<T> {
        Summary(summary.into(), self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_errors() {
        let mut items = NonEmpty::new("one");
        items.push("two");
        items.push("three");

        insta::assert_snapshot!(
            items.summary("OhNo, not again!").to_string(), @r"
            OhNo, not again!

            - one
            - two
            - three
            "
        );
    }

    #[test]
    fn summary_indents_multi_line_items_under_their_bullet() {
        let mut items = NonEmpty::new("9.4.x.0\n    ^\n\ninvalid version");
        items.push("two");

        insta::assert_snapshot!(
            items.summary("Failed").to_string(), @r"
            Failed

            - 9.4.x.0
                  ^

              invalid version
            - two
            "
        );
    }

    #[test]
    fn map_keeps_every_item_in_order() {
        let mut items = NonEmpty::new(1);
        items.push(2);
        assert_eq!(items.map(|n| n * 10), NonEmpty(vec![10, 20]));
    }

    #[test]
    fn compares_with_arrays_and_slices() {
        let mut items = NonEmpty::new(1);
        items.push(2);

        assert_eq!(items, [1, 2]);
        assert_eq!(&items, &[1, 2]);
        assert_eq!(items, *[1, 2].as_slice());
        assert_ne!(items, [1]);
        assert_ne!(items, [2, 1]);
    }

    #[test]
    fn into_iter_yields_owned_items() {
        let mut items = NonEmpty::new(String::from("a"));
        items.push(String::from("b"));
        let owned: Vec<String> = items.into_iter().collect();
        assert_eq!(owned, vec!["a", "b"]);
    }
}
