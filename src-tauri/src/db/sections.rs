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

/// A code fence that is currently open: its marker character and length.
type OpenFence = (char, usize);

/// The fence marker a line starts with: its character, its length and the
/// rest of the line. At most three spaces may come before it; deeper
/// indentation is an indented code block, not a fence.
fn fence_marker(line: &str) -> Option<(char, usize, &str)> {
	let unindented = unindent(line)?;
	let marker = unindented
		.chars()
		.next()
		.filter(|c| matches!(c, '`' | '~'))?;
	let length = unindented.chars().take_while(|c| *c == marker).count();
	// both markers are one byte long
	(length >= 3).then(|| (marker, length, &unindented[length..]))
}

/// `line` without its leading spaces, when there are at most three of
/// them (four or more make it an indented code block).
fn unindent(line: &str) -> Option<&str> {
	let unindented = line.trim_start_matches(' ');
	(line.len() - unindented.len() <= 3).then_some(unindented)
}

/// The lines of `doc`, each marked with whether it is a `#`/`##` section
/// heading. A line inside a fenced code block (``` or ~~~) is never a
/// heading - a shell snippet's `# comment` is code - and neither is one
/// indented four or more spaces. A fence left open runs to the end of
/// the document, as it does when the markdown is rendered.
pub(crate) fn doc_lines(doc: &str) -> impl Iterator<Item = DocLine<'_>> {
	let mut offset = 0;
	let mut fence: Option<OpenFence> = None;
	doc.split_inclusive('\n').map(move |raw| {
		let start = offset;
		offset += raw.len();
		let text = raw.strip_suffix('\n').unwrap_or(raw);
		let text = text.strip_suffix('\r').unwrap_or(text);
		let heading = match (fence, fence_marker(text)) {
			(Some((open, length)), Some((marker, closing, rest))) => {
				if marker == open && closing >= length && rest.trim().is_empty() {
					fence = None;
				}
				None
			}
			(Some(_), None) => None,
			// a backtick fence's info string cannot contain a backtick
			// (that line is inline code, not a fence)
			(None, Some((marker, length, rest))) => {
				if marker != '`' || !rest.contains('`') {
					fence = Some((marker, length));
				}
				None
			}
			(None, None) => {
				unindent(text).filter(|line| line.starts_with("# ") || line.starts_with("## "))
			}
		};
		DocLine {
			offset: start,
			text,
			heading,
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
	fn offsets_are_byte_positions_of_each_line() {
		let doc = "é\r\n## A\nlast";
		let lines: Vec<(usize, &str)> = doc_lines(doc).map(|l| (l.offset, l.text)).collect();
		assert_eq!(lines, vec![(0, "é"), (4, "## A"), (9, "last")]);
		assert_eq!(&doc[4..], "## A\nlast");
	}
}
