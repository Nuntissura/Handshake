use crate::{rule::Rule, Command, Keys, Row, Shortcuts, Source, When};

impl Shortcuts {
    /// The other commands on these keys that can be meant at the same moment, a longer or shorter shortcut included.
    pub fn others_on(&self, keys: &Keys, when: &When, command: &Command) -> Vec<Row> {
        self.rules()
            .filter(|rule| rule.command.is_some_and(|other| other != command) && clash(rule, keys, when))
            .filter_map(Row::of)
            .collect()
    }

    /// Two commands on the same keys, where at least one was set by the person. Among the start keys a more exact
    /// condition goes first on purpose.
    pub fn double_uses(&self) -> Vec<(Row, Row)> {
        let rules: Vec<&Rule> = self.rules().filter(|rule| rule.command.is_some()).collect();
        let mut found = Vec::new();
        for (index, rule) in rules.iter().enumerate() {
            for earlier in &rules[..index] {
                let by_person = rule.source == Source::Person || earlier.source == Source::Person;
                if by_person && rule.command != earlier.command && clash(rule, &earlier.keys, &earlier.when) {
                    found.extend(Row::of(rule).zip(Row::of(earlier)));
                }
            }
        }
        found
    }
}

fn clash(rule: &Rule, keys: &Keys, when: &When) -> bool {
    (rule.keys.starts_with(keys.chords()) || keys.starts_with(rule.keys.chords())) && rule.when.can_meet(when)
}
