# icu_segmenter_data without dictionaries

Slint always asks for the dictionaries of Chinese, Japanese, Thai, Lao, Khmer and Burmese words. They are 3 MB, a seventh of the program, and Albumen hardly needs them:

- Chinese and Japanese lines break between characters by the rules in this crate. The dictionary only decides what a double click in a text field selects, which now is one character.
- Thai, Lao, Khmer and Burmese lines may break between any two characters instead of between words.

Everything else is unchanged data of [icu_segmenter_data 2.4.0](https://crates.io/crates/icu_segmenter_data/2.4.0) under its own [license](LICENSE).

After an update of Slint, `cargo` warns that this patch is not used if another version is needed. Then run `python3 scripts/trim_segmenter.py <folder of the new version>`, or delete this folder and the patch in `Cargo.toml` if Slint has made the dictionaries optional.
