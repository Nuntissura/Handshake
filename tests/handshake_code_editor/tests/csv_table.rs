use handshake_code_editor_csv_table::{Filter, Order, Table, View};

fn edited(text: &str, row: usize, column: usize, value: &str) -> String {
    let table = Table::read(text.to_owned(), ',').unwrap();
    let (edit, after) = table.edit(row, column, value).unwrap().unwrap();
    let mut written = text.to_owned();
    written.replace_range(edit.range, &edit.new);
    assert_eq!(written, after.text());
    assert_eq!(after.value(row, column), value);
    written
}

#[test]
fn editing_a_cell_keeps_every_other_byte() {
    let text = "\u{feff}name, \"note\"\r\n\"a \"\"b\"\"\",\"two\nlines\"\n\nlast,\"x\"";
    assert_eq!(edited(text, 1, 0, "c"), text.replace("\"a \"\"b\"\"\"", "\"c\""));
    assert_eq!(edited(text, 0, 0, "a,\"b\""), text.replace("name", "\"a,\"\"b\"\"\""));
    assert_eq!(edited(text, 2, 2, "new"), text.replace("\n\nlast", "\n,,new\nlast"));
    assert_eq!(edited(text, 3, 1, ""), text.replace("\"x\"", "\"\""));
    assert_eq!(edited("a\nb", 1, 0, ""), "a\n\"\"");
}

/// Every cell of texts with wrong quotes gets awkward values: each edit changes one cell or is refused.
#[test]
fn wrong_quotes_never_change_another_cell() {
    for text in ["\"a,b\n\"c\",d\ne\"f,\"g\"h\n", "\",\"\"\n\"\"\",\"\n", "a\rb,\"c\r\n\"\"d,e\"\r\n,"] {
        let table = Table::read(text.to_owned(), ',').unwrap();
        for row in 0..table.row_count() {
            for column in 0..table.ranges(row).count() + 1 {
                for value in ["", "x", "\"", "\",", ",\"", "\n", "\"\"\n\"", "\r"] {
                    let Ok(Some((_, after))) = table.edit(row, column, value) else { continue };
                    assert_eq!(after.row_count(), table.row_count());
                    for other in 0..table.row_count() {
                        for cell in 0..table.ranges(other).count() {
                            if (other, cell) != (row, column) {
                                assert_eq!(after.value(other, cell), table.value(other, cell), "{text:?} {value:?}");
                            }
                        }
                    }
                    assert_eq!(after.value(row, column), value);
                }
            }
        }
    }
}

#[test]
fn sorting_and_filtering_leave_the_text_alone() {
    let text = "n,word\n10,b\n9,a\n,c\n";
    let table = Table::read(text.to_owned(), ',').unwrap();
    let mut view = View { header: true, order: Some(Order { column: 0, descending: false }), filters: Vec::new() };
    assert_eq!(view.rows(&table), [0, 2, 1, 3]);
    view.filters.push(Filter { column: Some(1), text: "C".to_owned() });
    assert_eq!(view.rows(&table), [0, 3]);
    assert_eq!(table.text(), text);
}
