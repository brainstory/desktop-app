//! The one definition of "a section heading" in a result document.
//! Everything that splits a document into sections, counts them or looks
//! for the trailing notes section walks the same lines, so their indexes
//! and offsets can never disagree.

/// One line of a document.
pub(crate) struct DocLine<'a> {
	/// byte offset of the line's first character in the document
	pub offset: usize,
	/// the line without its line ending
	pub text: &'a str,
	/// the heading as written from its first `#` on, when this line is a
	/// `#`/`##` section heading
	pub heading: Option<&'a str>,
}

/// A code fence that is currently open.
#[derive(Clone, Copy)]
struct OpenFence {
	marker: char,
	length: usize,
	/// column where the content of the list item holding the fence
	/// starts; 0 outside a list
	container: usize,
}

/// The fence marker `text` (without its indentation) starts with: its
/// character, its length and the rest of the line.
fn fence_marker(text: &str) -> Option<(char, usize, &str)> {
	let marker = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
	let length = text.chars().take_while(|c| *c == marker).count();
	// both markers are one byte long
	(length >= 3).then(|| (marker, length, &text[length..]))
}

/// `text`, which starts at `column`, without its leading whitespace, and
/// the column it then starts at. A tab reaches to the next multiple of 4.
fn skip_indent(text: &str, mut column: usize) -> (usize, &str) {
	let rest = text.trim_start_matches([' ', '\t']);
	for c in text[..text.len() - rest.len()].chars() {
		column += if c == '\t' { 4 - column % 4 } else { 1 };
	}
	(column, rest)
}

/// The length of the list-item marker (`-`, `*`, `+`, `1.` or `1)`) that
/// `text` starts with. Whitespace or the end of the line must follow it.
fn list_marker(text: &str) -> Option<usize> {
	let digits = text.bytes().take_while(u8::is_ascii_digit).count();
	let markers: &[char] = match digits {
		0 => &['-', '*', '+'],
		1..=9 => &['.', ')'],
		_ => return None,
	};
	let rest = text[digits..].strip_prefix(markers)?;
	(rest.is_empty() || rest.starts_with([' ', '\t'])).then_some(digits + 1)
}

/// Read a line that is not inside a fence: `lists` (the content columns
/// of the list items that are open, outermost first) is brought up to
/// date, and the fence the line opens is returned. Up to three spaces
/// may come before a fence, counted from the content of the list item
/// it is in; deeper indentation is an indented code block.
fn opened_fence(text: &str, lists: &mut Vec<usize>) -> Option<OpenFence> {
	let (mut column, mut rest) = skip_indent(text, 0);
	if rest.is_empty() {
		// a blank line ends no list item
		return None;
	}
	while lists.last().is_some_and(|content| *content > column) {
		lists.pop();
	}
	let mut container = lists.last().copied().unwrap_or(0);
	while column - container <= 3 {
		let Some(width) = list_marker(rest) else {
			let (marker, length, info) = fence_marker(rest)?;
			// a backtick fence's info string cannot contain a backtick
			// (that line is inline code, not a fence)
			return (marker != '`' || !info.contains('`')).then_some(OpenFence {
				marker,
				length,
				container,
			});
		};
		let after = column + width;
		(column, rest) = skip_indent(&rest[width..], after);
		// the item's content starts at its text, except when the item
		// is empty or starts with an indented code block
		container = if rest.is_empty() || column - after > 4 {
			after + 1
		} else {
			column
		};
		lists.push(container);
		if rest.is_empty() {
			return None;
		}
	}
	None
}

/// The lines of `doc`, each marked with whether it is a `#`/`##` section
/// heading. A line inside a fenced code block (``` or ~~~) is never a
/// heading - a shell snippet's `# comment` is code - and neither is one
/// indented four or more spaces. A fence left open runs to the end of
/// the list item it is in, or else of the document, as it does when the
/// markdown is rendered. Only a closing line indented less than its list
/// item is read more leniently: it still closes the fence, instead of
/// opening a new one that would hide every later heading.
pub(crate) fn doc_lines(doc: &str) -> impl Iterator<Item = DocLine<'_>> {
	let mut offset = 0;
	let mut fence: Option<OpenFence> = None;
	let mut lists: Vec<usize> = Vec::new();
	doc.split_inclusive('\n').map(move |raw| {
		let start = offset;
		offset += raw.len();
		let text = raw.strip_suffix('\n').unwrap_or(raw);
		let text = text.strip_suffix('\r').unwrap_or(text);
		let (column, unindented) = skip_indent(text, 0);
		let mut in_code = false;
		if let Some(open) = fence {
			let closes = column <= open.container + 3
				&& fence_marker(unindented).is_some_and(|(marker, length, rest)| {
					marker == open.marker && length >= open.length && rest.trim().is_empty()
				});
			// text to the left of the list item ends the item, and the
			// fence with it
			in_code = closes || unindented.is_empty() || column >= open.container;
			if closes || !in_code {
				fence = None;
			}
		}
		if !in_code {
			fence = opened_fence(text, &mut lists);
		}
		let is_heading = !in_code
			&& column <= 3
			&& (unindented.starts_with("# ") || unindented.starts_with("## "));
		DocLine {
			offset: start,
			text,
			heading: is_heading.then_some(unindented),
		}
	})
}

#[cfg(test)]
mod tests {
	use super::doc_lines;

	fn headings(doc: &str) -> Vec<&str> {
		doc_lines(doc).filter_map(|line| line.heading).collect()
	}

	#[test]
	fn only_h1_and_h2_lines_are_section_headings() {
		assert_eq!(
			headings("# T\ntext\n## A\n### deeper\n#no space\n   ## B\r\n"),
			vec!["# T", "## A", "## B"]
		);
	}

	#[test]
	fn fenced_and_indented_code_is_never_a_heading() {
		let doc = "# T\n\n```bash\n# install deps\nnpm i\n```\n\n~~~\n## not a heading\n~~~\n\n    # indented code\n\t# tabbed code\n\n## Real";
		assert_eq!(headings(doc), vec!["# T", "## Real"]);
	}

	#[test]
	fn a_fence_closes_only_on_a_matching_marker() {
		// a shorter run, another marker, or a marker followed by text
		// does not close the block
		let doc = "````\n```\n# still code\n~~~~\n```` not a close\n# code too\n````\n# Heading";
		assert_eq!(headings(doc), vec!["# Heading"]);
		// inline code that merely starts a line opens nothing
		assert_eq!(
			headings("```not a fence``` text\n# Heading"),
			vec!["# Heading"]
		);
		// an unclosed fence runs to the end of the document
		assert_eq!(headings("# T\n```\n# code"), vec!["# T"]);
	}

	#[test]
	fn a_fence_opened_on_a_list_item_line_closes_with_the_item() {
		for open_and_close in [
			"- ```bash\n  # comment\n  npm i\n  ```",
			"* ~~~\n  # comment\n  ~~~",
			"1. ```bash\n   # comment\n\n   npm i\n   ```",
			"10) ```\n    # comment\n    ```",
			"-\t```\n\t# comment\n\t```",
			"- 1. ```\n     # comment\n     ```",
			// the closing line is not indented at all
			"- ```bash\n  # comment\n```",
			// never closed: the fence ends with the list item
			"- ```bash\n  # comment\n\nText after the list.",
		] {
			let doc = format!("# T\n\n## Setup\n\n{open_and_close}\n\n## Next\nx\n\n## Last\ny");
			assert_eq!(
				headings(&doc),
				vec!["# T", "## Setup", "## Next", "## Last"],
				"{open_and_close}"
			);
		}
	}

	#[test]
	fn a_fence_inside_a_list_item_is_indented_relative_to_the_item() {
		// opener three columns in, closer four: both within the item
		let doc = "1. step\n\n   ```bash\n   # comment\n    ```\n\n## Next";
		assert_eq!(headings(doc), vec!["## Next"]);
		// after the list, four spaces are an indented code block again
		let doc = "- item\n\nText.\n\n    ```\n\n## Next";
		assert_eq!(headings(doc), vec!["## Next"]);
		// list-like text is not a list item
		assert_eq!(headings("-```\n## Next"), vec!["## Next"]);
		// a list marker inside a fence is code, and closes nothing
		assert_eq!(
			headings("```\n- ```\n# code\n```\n## Next"),
			vec!["## Next"]
		);
	}

	#[test]
	fn offsets_are_byte_positions_of_each_line() {
		let doc = "é\r\n## A\nlast";
		let lines: Vec<(usize, &str)> = doc_lines(doc).map(|l| (l.offset, l.text)).collect();
		assert_eq!(lines, vec![(0, "é"), (4, "## A"), (9, "last")]);
		assert_eq!(&doc[4..], "## A\nlast");
	}
}
