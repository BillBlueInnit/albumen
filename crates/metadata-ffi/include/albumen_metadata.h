#ifndef ALBUMEN_METADATA_H
#define ALBUMEN_METADATA_H

/*
 * Stable C99 ABI over pure-Rust albumen-metadata (ADR 0009, Option A).
 * Keep synchronized with crates/metadata-ffi/src/lib.rs.
 * Default workspace builds intentionally do not run cbindgen (ADR 0004).
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ALBUMEN_METADATA_ABI_VERSION 1u

typedef enum AlbumenMetadataStatus {
    ALBUMEN_METADATA_OK = 0,
    ALBUMEN_METADATA_UNKNOWN_TAG = 1,
    ALBUMEN_METADATA_READ_ONLY_TAG = 2,
    ALBUMEN_METADATA_UNSUPPORTED_WRITE_FORMAT = 3,
    ALBUMEN_METADATA_INVALID_VALUE = 4,
    ALBUMEN_METADATA_OUT_OF_RANGE = 5,
    ALBUMEN_METADATA_UNSAFE_PAYLOAD = 6,
    ALBUMEN_METADATA_NUMERIC_OVERFLOW = 7,
    ALBUMEN_METADATA_PIXEL_VERIFICATION_FAILED = 8,
    ALBUMEN_METADATA_INVALID_STAGING_PATH = 9,
    ALBUMEN_METADATA_HOOK_FAILED = 10,
    ALBUMEN_METADATA_INVALID_FILE_NAME = 11,
    ALBUMEN_METADATA_IO = 12,
    ALBUMEN_METADATA_CLOUD_PLACEHOLDER_BLOCKED = 13,
    ALBUMEN_METADATA_NULL_POINTER = 100,
    ALBUMEN_METADATA_INTERNAL_PANIC = 101,
    ALBUMEN_METADATA_NOT_IMPLEMENTED = 102
} AlbumenMetadataStatus;

#define ALBUMEN_METADATA_STATUS_CLOUD_PLACEHOLDER_BLOCKED \
    ALBUMEN_METADATA_CLOUD_PLACEHOLDER_BLOCKED

typedef enum AlbumenImageFormat {
    ALBUMEN_IMAGE_FORMAT_UNKNOWN = 0,
    ALBUMEN_IMAGE_FORMAT_JPEG = 1,
    ALBUMEN_IMAGE_FORMAT_PNG = 2,
    ALBUMEN_IMAGE_FORMAT_WEBP = 3,
    ALBUMEN_IMAGE_FORMAT_GIF = 4,
    ALBUMEN_IMAGE_FORMAT_HEIF = 5,
    ALBUMEN_IMAGE_FORMAT_AVIF = 6
} AlbumenImageFormat;

typedef enum AlbumenRotationStep {
    ALBUMEN_ROTATION_CW90 = 0,
    ALBUMEN_ROTATION_CCW90 = 1,
    ALBUMEN_ROTATION_ROTATE_180 = 2,
    ALBUMEN_ROTATION_FLIP_H = 3,
    ALBUMEN_ROTATION_FLIP_V = 4
} AlbumenRotationStep;

typedef enum AlbumenTagCategory {
    ALBUMEN_TAG_CATEGORY_DATE_TIME = 0,
    ALBUMEN_TAG_CATEGORY_CAMERA = 1,
    ALBUMEN_TAG_CATEGORY_LENS = 2,
    ALBUMEN_TAG_CATEGORY_EXPOSURE = 3,
    ALBUMEN_TAG_CATEGORY_COLOR = 4,
    ALBUMEN_TAG_CATEGORY_IMAGE = 5,
    ALBUMEN_TAG_CATEGORY_LOCATION = 6,
    ALBUMEN_TAG_CATEGORY_DESCRIPTION = 7,
    ALBUMEN_TAG_CATEGORY_ORGANIZATION = 8,
    ALBUMEN_TAG_CATEGORY_CONTAINER = 9,
    ALBUMEN_TAG_CATEGORY_COMPOSITE = 10
} AlbumenTagCategory;

typedef enum AlbumenValueKind {
    ALBUMEN_VALUE_KIND_TEXT = 0,
    ALBUMEN_VALUE_KIND_RATIONAL = 1,
    ALBUMEN_VALUE_KIND_U16 = 2,
    ALBUMEN_VALUE_KIND_U32 = 3,
    ALBUMEN_VALUE_KIND_I32 = 4,
    ALBUMEN_VALUE_KIND_F64 = 5,
    ALBUMEN_VALUE_KIND_DATE_TIME = 6,
    ALBUMEN_VALUE_KIND_OFFSET = 7,
    ALBUMEN_VALUE_KIND_ENUM = 8,
    ALBUMEN_VALUE_KIND_STRING_LIST = 9,
    ALBUMEN_VALUE_KIND_GPS_COORD = 10
} AlbumenValueKind;

typedef enum AlbumenEditability {
    ALBUMEN_EDITABILITY_READ_WRITE = 0,
    ALBUMEN_EDITABILITY_READ_ONLY_DERIVED = 1,
    ALBUMEN_EDITABILITY_READ_ONLY_CONTAINER = 2
} AlbumenEditability;

#define ALBUMEN_FORMAT_MASK_NONE 0u
#define ALBUMEN_FORMAT_MASK_JPEG (1u << 0)
#define ALBUMEN_FORMAT_MASK_PNG (1u << 1)
#define ALBUMEN_FORMAT_MASK_WEBP (1u << 2)
#define ALBUMEN_FORMAT_MASK_GIF (1u << 3)
#define ALBUMEN_FORMAT_MASK_HEIF (1u << 4)
#define ALBUMEN_FORMAT_MASK_AVIF (1u << 5)
#define ALBUMEN_FORMAT_MASK_V1_WRITABLE \
    (ALBUMEN_FORMAT_MASK_JPEG | ALBUMEN_FORMAT_MASK_PNG | ALBUMEN_FORMAT_MASK_WEBP)

typedef struct AlbumenOwnedString {
    char *ptr;
} AlbumenOwnedString;

/*
 * Read-only catalog tag definition.
 * String pointers reference static UTF-8 memory valid for the lifetime of the
 * loaded library and are NOT guaranteed to be NUL-terminated; always use the
 * matching `*_len` byte count.
 */
typedef struct AlbumenTagDef {
    const char *id;
    size_t id_len;
    const char *ifd_path;
    size_t ifd_path_len;
    const char *english_name;
    size_t english_name_len;
    const char *zh_label;
    size_t zh_label_len;
    const char *en_label;
    size_t en_label_len;
    uint32_t category;
    bool is_common;
    uint32_t value_kind;
    uint32_t editability;
    uint8_t writable_formats_mask;
} AlbumenTagDef;

/*
 * Borrowed UTF-8 tag edit pair for albumen_metadata_apply_edits.
 * Set value = NULL (with value_len = 0) to remove the tag.
 */
typedef struct AlbumenEdit {
    const uint8_t *tag_id;
    size_t tag_id_len;
    const uint8_t *value;
    size_t value_len;
} AlbumenEdit;

/*
 * Host callbacks invoked around atomic file replacement (ADR 0009).
 * Both callbacks are required for apply_edits and rotate_file. Path slices are
 * valid UTF-8 for the duration of the call and are NOT guaranteed NUL-terminated.
 * Return 0 on success or any non-zero code on failure.
 * Callbacks MUST NOT throw C++ exceptions or call longjmp across the C ABI.
 */
typedef struct AlbumenHooks {
    void *ctx;
    int32_t (*before_replace)(void *ctx, const uint8_t *target_utf8, size_t target_len);
    int32_t (*replace_atomic)(
        void *ctx,
        const uint8_t *target_utf8,
        size_t target_len,
        const uint8_t *staged_utf8,
        size_t staged_len
    );
} AlbumenHooks;

/* Returns ALBUMEN_METADATA_ABI_VERSION (1). */
uint32_t albumen_metadata_abi_version(void);

/* Returns the number of tag definitions in the built-in catalog. */
size_t albumen_metadata_tag_count(void);

/* Populates *out_def with the tag definition at `index`. */
int32_t albumen_metadata_tag_get(size_t index, AlbumenTagDef *out_def);

/*
 * Searches the catalog and copies up to `capacity` matching indices into
 * `out_indices`. Always writes the full match count to `*out_total`.
 * Pass `out_indices = NULL, capacity = 0` to query total count only.
 * Pass `query_utf8 = NULL, query_len = 0` to match all (or all common) tags.
 */
int32_t albumen_metadata_tag_search(
    const uint8_t *query_utf8,
    size_t query_len,
    bool common_only,
    size_t *out_indices,
    size_t capacity,
    size_t *out_total
);

/* Returns true when `format` (AlbumenImageFormat value) supports in-place write-back. */
bool albumen_metadata_supports_write(uint32_t format);

/*
 * Validates `value_utf8` against `tag_id_utf8`. On error, writes an owned
 * NUL-terminated UTF-8 message to `*out_error` (if non-null), which must be
 * released with `albumen_metadata_free_string`.
 */
int32_t albumen_metadata_validate_value(
    const uint8_t *tag_id_utf8,
    size_t tag_id_len,
    const uint8_t *value_utf8,
    size_t value_len,
    char **out_error
);

/* Parses an exposure time string ("1/125", "0.008") into reduced num/den. */
int32_t albumen_metadata_parse_exposure_time(
    const uint8_t *text_utf8,
    size_t text_len,
    uint32_t *out_num,
    uint32_t *out_den
);

/*
 * Reads container metadata from `path_utf8` and writes a deterministic RFC 8259
 * JSON snapshot to `*out_json`. Refuses cloud placeholders with
 * ALBUMEN_METADATA_CLOUD_PLACEHOLDER_BLOCKED (13) before opening disk (ADR 0007).
 * Release `*out_json` with `albumen_metadata_free_string`.
 *
 * JSON object schema:
 * {
 *   "format": "jpeg"|"png"|"webp"|"gif"|"heif"|"avif"|"unknown",
 *   "width": number|null,
 *   "height": number|null,
 *   "orientation": 1..8,
 *   "bits_per_sample": number|null,
 *   "color_components": number|null,
 *   "encoding_process": string|null,
 *   "image_data_hash": "<64 lowercase hex>"|null,
 *   "icc_profile_len": number|null,
 *   "has_maker_note": bool,
 *   "maker_note_len": number|null,
 *   "exif_little_endian": bool|null,
 *   "entries": { "<canonical.tag_id>": ["<value>"] }
 * }
 */
int32_t albumen_metadata_read_file_json(
    const uint8_t *path_utf8,
    size_t path_len,
    bool is_cloud_placeholder,
    char **out_json
);

/*
 * Applies metadata edits and/or an XMP packet through ADR 0009's 6-step
 * verified atomic write pipeline (JPEG, PNG, WebP only in v1).
 * - `edit_count == 0` with `edits == NULL` is allowed when `xmp_packet != NULL`.
 * - Non-null `xmp_packet` with `xmp_packet_len == 0` is rejected with INVALID_VALUE.
 * - Each edit with `value == NULL` (`value_len == 0`) removes the tag.
 * - `hooks` and both callbacks must be non-null.
 * - If `out_digest_32` is non-null, writes the verified 32-byte bitstream BLAKE3 digest.
 * - If `out_error` is non-null, writes an owned error string on failure.
 */
int32_t albumen_metadata_apply_edits(
    const uint8_t *path_utf8,
    size_t path_len,
    uint32_t format,
    bool is_cloud_placeholder,
    const AlbumenEdit *edits,
    size_t edit_count,
    const uint8_t *xmp_packet,
    size_t xmp_packet_len,
    const AlbumenHooks *hooks,
    uint8_t *out_digest_32,
    char **out_error
);

/*
 * Losslessly rotates `target_path` by updating EXIF Orientation through the D4
 * dihedral group (`AlbumenRotationStep`) and ADR 0009's 6-step atomic writer.
 * Optional `out_new_orientation`, `out_digest_32`, and `out_error` may be NULL.
 */
int32_t albumen_metadata_rotate_file(
    const uint8_t *target_path,
    size_t target_path_len,
    uint32_t format,
    uint32_t step,
    bool is_cloud_placeholder,
    const AlbumenHooks *hooks,
    uint8_t *out_new_orientation,
    uint8_t *out_digest_32,
    char **out_error
);

/* Returns a static NUL-terminated ASCII message describing `status_code`. */
const char *albumen_metadata_format_status(int32_t status_code);

/* Frees an owned string returned by this library. Safe to call with NULL. */
void albumen_metadata_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* ALBUMEN_METADATA_H */
