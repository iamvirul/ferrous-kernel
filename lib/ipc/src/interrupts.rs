//! [`InterruptLines`]: which interrupts go to whom, and how far each one is
//! (ADR-0018).

use ferrous_cap::INTERRUPT_LINES;

/// The line is bound already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineInUse;

/// How far the interrupt of a bound line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// The line is open: the next interrupt can come.
    Open,
    /// It came, and nobody has been told yet.
    Raised,
    /// Somebody was told, and has not acknowledged it.
    Told,
}

/// The interrupt lines, each bound to at most one `B`.
///
/// # Invariant
///
/// The kernel keeps a line masked unless it is bound and its interrupt was
/// acknowledged. So each interrupt is told once, and a device that goes on
/// asking cannot keep the CPU from everything else.
#[derive(Debug)]
pub struct InterruptLines<B> {
    lines: [Option<(B, Progress)>; INTERRUPT_LINES],
}

impl<B> InterruptLines<B> {
    /// Nothing is bound. `const` so it can initialise a `static`.
    pub const fn new() -> Self {
        Self {
            lines: [const { None }; INTERRUPT_LINES],
        }
    }

    /// Bind `line`. The caller then opens it.
    ///
    /// # Errors
    ///
    /// [`LineInUse`]; the binding that is there stays.
    ///
    /// # Panics
    ///
    /// If there is no such line (a kernel bug).
    pub fn bind(&mut self, line: u8, binding: B) -> Result<(), LineInUse> {
        let slot = &mut self.lines[usize::from(line)];
        if slot.is_some() {
            return Err(LineInUse);
        }
        *slot = Some((binding, Progress::Open));
        Ok(())
    }

    /// The interrupt of `line` came, and the caller has masked it. Returns whom
    /// to tell, or `None` if it was not expected.
    pub fn raise(&mut self, line: u8) -> Option<&B> {
        match self.lines.get_mut(usize::from(line)) {
            Some(Some((binding, progress @ Progress::Open))) => {
                *progress = Progress::Raised;
                Some(binding)
            }
            _ => None,
        }
    }

    /// Take the next interrupt that somebody must be told of, among those that
    /// are `wanted`. The lowest line comes first.
    pub fn take(&mut self, wanted: impl Fn(&B) -> bool) -> Option<&B> {
        let mut lines = self.lines.iter_mut().flatten();
        let (binding, progress) = lines.find(|(b, p)| *p == Progress::Raised && wanted(b))?;
        *progress = Progress::Told;
        Some(binding)
    }

    /// Whoever was told is done with it. Returns the line, which the caller
    /// then opens, or `None` if `of` has no interrupt that was told.
    pub fn acknowledge(&mut self, of: impl Fn(&B) -> bool) -> Option<u8> {
        self.lines.iter_mut().zip(0..).find_map(|(slot, line)| {
            let (_, progress) = slot
                .as_mut()
                .filter(|(b, p)| *p == Progress::Told && of(b))?;
            *progress = Progress::Open;
            Some(line)
        })
    }

    /// End one binding that is `unwanted`, whatever became of its interrupt.
    /// Returns the line, which the caller then masks. Call until `None`.
    pub fn unbind(&mut self, unwanted: impl Fn(&B) -> bool) -> Option<u8> {
        self.lines.iter_mut().zip(0..).find_map(|(slot, line)| {
            slot.take_if(|(b, _)| unwanted(b))?;
            Some(line)
        })
    }

    /// Every binding with its line.
    pub fn iter(&self) -> impl Iterator<Item = (u8, &B)> + '_ {
        let lines = self.lines.iter().zip(0..);
        lines.filter_map(|(slot, line)| slot.as_ref().map(|(b, _)| (line, b)))
    }
}

impl<B> Default for InterruptLines<B> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    type Lines = InterruptLines<&'static str>;

    fn all(_: &&str) -> bool {
        true
    }

    fn with(bindings: &[(u8, &'static str)]) -> Lines {
        let mut lines = Lines::new();
        for (line, name) in bindings {
            lines.bind(*line, *name).unwrap();
        }
        lines
    }

    #[test]
    fn an_interrupt_is_told_once_and_again_after_it_was_acknowledged() {
        let mut lines = with(&[(4, "serial")]);
        for _ in 0..3 {
            assert_eq!(lines.take(all), None, "nothing came");
            assert_eq!(lines.acknowledge(all), None, "nothing to acknowledge");
            assert_eq!(lines.raise(4), Some(&"serial"));
            assert_eq!(lines.acknowledge(all), None, "nobody knows of it yet");
            assert_eq!(lines.take(all), Some(&"serial"));
            assert_eq!(lines.take(all), None, "only once");
            assert_eq!(lines.acknowledge(all), Some(4));
        }
    }

    #[test]
    fn a_line_that_should_be_masked_tells_nobody() {
        let mut lines = with(&[(4, "serial")]);
        for line in [0, 3, 5, 15, 16, 255] {
            assert_eq!(lines.raise(line), None, "{line}");
        }
        lines.raise(4).unwrap();
        assert_eq!(lines.raise(4), None, "raised already");
        lines.take(all).unwrap();
        assert_eq!(lines.raise(4), None, "not acknowledged");
        assert_eq!(lines.take(all), None);
    }

    #[test]
    fn a_line_has_one_binding() {
        let mut lines = with(&[(4, "serial")]);
        assert_eq!(lines.bind(4, "thief"), Err(LineInUse));
        assert_eq!(lines.raise(4), Some(&"serial"));
        assert_eq!(lines.bind(4, "thief"), Err(LineInUse));
        assert_eq!(lines.bind(15, "other"), Ok(()));
        let bound: Vec<_> = lines.iter().collect();
        assert_eq!(bound, [(4, &"serial"), (15, &"other")]);
    }

    #[test]
    fn each_gets_its_own_interrupts() {
        let mut lines = with(&[(1, "keyboard"), (4, "serial"), (12, "mouse")]);
        for line in [12, 4, 1] {
            lines.raise(line).unwrap();
        }
        assert_eq!(lines.take(|b| *b == "serial"), Some(&"serial"));
        assert_eq!(lines.take(|b| *b == "serial"), None);
        assert_eq!(lines.take(all), Some(&"keyboard"), "the lowest line");
        assert_eq!(lines.acknowledge(|b| *b == "mouse"), None, "not told");
        assert_eq!(lines.acknowledge(|b| *b == "serial"), Some(4));
        assert_eq!(lines.acknowledge(|b| *b == "serial"), None, "only once");
        assert_eq!(lines.take(all), Some(&"mouse"));
    }

    #[test]
    fn unbinding_forgets_the_interrupt_at_any_point() {
        for steps in 0..3 {
            let mut lines = with(&[(1, "keyboard"), (4, "serial")]);
            if steps > 0 {
                lines.raise(4).unwrap();
            }
            if steps > 1 {
                lines.take(all).unwrap();
            }
            assert_eq!(lines.unbind(|b| *b == "serial"), Some(4));
            assert_eq!(lines.unbind(|b| *b == "serial"), None);
            assert_eq!(lines.take(all), None);
            assert_eq!(lines.acknowledge(all), None);
            assert_eq!(lines.raise(4), None, "{steps}");
            // The next one starts afresh.
            lines.bind(4, "next").unwrap();
            assert_eq!(lines.take(all), None);
            assert_eq!(lines.raise(4), Some(&"next"));
            assert_eq!(lines.iter().count(), 2);
        }
    }

    #[test]
    fn unbinding_goes_on_until_none_is_left() {
        let mut lines = with(&[(1, "a"), (4, "b"), (7, "a")]);
        let mut ended = Vec::new();
        while let Some(line) = lines.unbind(|b| *b == "a") {
            ended.push(line);
        }
        assert_eq!(ended, [1, 7]);
        assert_eq!(lines.iter().count(), 1);
    }
}
