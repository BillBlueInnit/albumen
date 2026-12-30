"""Copy the data of icu_segmenter_data without its dictionaries, see vendor/icu_segmenter_data."""
from pathlib import Path
import re
import shutil
import sys

KEPT = ["break_grapheme_cluster_v1", "break_line_v1", "break_sentence_override_v1",
        "break_sentence_v1", "break_word_override_v1", "break_word_v1"]
EMPTIED = ["dictionary_auto_v2", "dictionary_extended_v2"]
# A dictionary with one word that no text contains: the character U+FFFF. As a list of UTF-16
# units, it says "match one unit", "U+FFFF" and "the word ends here".
EMPTY = (r'icu::segmenter::provider::DictionaryBreakData::Char16Trie(icu::collections::char16trie::Char16Trie { '
         r'data: unsafe { zerovec::ZeroVec::from_bytes_unchecked(b"0\0\xFF\xFF\0\x80") } })')


def main(source):
    target = Path(__file__).parent.parent / "vendor/icu_segmenter_data"
    shutil.copy(source / "LICENSE", target / "LICENSE")
    shutil.copy(source / "src/lib.rs", target / "src/lib.rs")
    # The crate can also read data from elsewhere, which is not needed.
    lib = re.sub(r"#\[cfg\(icu4x_custom_data\)\]\n.*\n#\[cfg\(not\(icu4x_custom_data\)\)\]\n", "",
                 (source / "src/lib.rs").read_text(encoding="utf-8"))
    (target / "src/lib.rs").write_text(lib, encoding="utf-8")
    for old in (target / "data").iterdir():
        old.unlink()
    for name in KEPT:
        shutil.copy(source / f"data/segmenter_{name}.rs.data", target / "data")
    for name in EMPTIED:
        text = (source / f"data/segmenter_{name}.rs.data").read_text(encoding="utf-8")
        start = re.search(r"const VALUES\s*:.*?=\s*&\s*\[", text, re.S)
        end = re.compile(r"\]\s*;\s*unsafe\s*\{\s*icu_provider\s*::\s*baked").search(text, start.end())
        words = text[start.end():end.start()].count("DictionaryBreakData")
        text = text[:start.end()] + ", ".join([EMPTY] * words) + text[end.start():]
        text = re.sub(r"/// \* \d+B(\[\^1\])? for the actual data.*\n", "/// * nothing, because the words were removed\n", text)
        (target / f"data/segmenter_{name}.rs.data").write_text(text, encoding="utf-8")
    # The list of files and, below it, the macro that uses all of them.
    removed = "|".join(path.name.removeprefix("segmenter_").removesuffix(".rs.data")
                       for path in (source / "data").glob("segmenter_*")
                       if path.name.removeprefix("segmenter_").removesuffix(".rs.data") not in KEPT + EMPTIED)
    index = (source / "data/mod.rs").read_text(encoding="utf-8")
    index = re.sub(rf'^.*(include!\("segmenter_|impl_segmenter_)({removed})\b.*\n', "", index, flags=re.M)
    (target / "data/mod.rs").write_text(index, encoding="utf-8")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
