#include "albumen_metadata.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static int32_t reject_before(void *ctx, const uint8_t *target, size_t len) {
    (void)ctx;
    (void)target;
    (void)len;
    return 0;
}

static int32_t reject_replace(
    void *ctx,
    const uint8_t *target,
    size_t target_len,
    const uint8_t *staged,
    size_t staged_len
) {
    (void)ctx;
    (void)target;
    (void)target_len;
    (void)staged;
    (void)staged_len;
    return -1;
}

int main(int argc, char **argv) {
    AlbumenTagDef tag;
    size_t count = 0;
    char *json = NULL;
    char *err = NULL;
    const uint8_t bad_utf8[] = {0xFFu, 0xFEu, 0x80u};
    const uint8_t tag_id[] = "IFD0:Artist";
    const uint8_t val[] = "AbiTest";
    AlbumenEdit edit = {tag_id, sizeof(tag_id) - 1, val, sizeof(val) - 1};
    AlbumenHooks bad_hooks = {NULL, NULL, NULL};
    AlbumenHooks fail_hooks = {NULL, reject_before, reject_replace};

    assert(argc >= 2);
    assert(albumen_metadata_abi_version() == ALBUMEN_METADATA_ABI_VERSION);
    assert(albumen_metadata_tag_search(NULL, 0, false, NULL, 0, &count) == ALBUMEN_METADATA_OK);
    assert(count == albumen_metadata_tag_count() && count > 0);
    assert(albumen_metadata_tag_get(0, &tag) == ALBUMEN_METADATA_OK && tag.id_len > 0);
    assert(albumen_metadata_tag_get(count, &tag) == ALBUMEN_METADATA_OUT_OF_RANGE);

    /* Null pointer guards. */
    assert(albumen_metadata_tag_get(0, NULL) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_tag_search(NULL, 1, false, NULL, 0, &count) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_tag_search(NULL, 0, false, NULL, 0, NULL) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_validate_value(NULL, 0, NULL, 0, &err) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_read_file_json(NULL, 0, false, &json) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_read_file_json((const uint8_t *)argv[1], strlen(argv[1]), false, NULL) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_apply_edits(NULL, 0, ALBUMEN_IMAGE_FORMAT_PNG, false, &edit, 1, NULL, 0, &fail_hooks, NULL, &err) == ALBUMEN_METADATA_NULL_POINTER);
    assert(albumen_metadata_apply_edits((const uint8_t *)argv[1], strlen(argv[1]), ALBUMEN_IMAGE_FORMAT_PNG, false, &edit, 1, NULL, 0, &bad_hooks, NULL, &err) == ALBUMEN_METADATA_NULL_POINTER);
    albumen_metadata_free_string(err);
    err = NULL;
    assert(albumen_metadata_rotate_file(NULL, 0, ALBUMEN_IMAGE_FORMAT_PNG, ALBUMEN_ROTATION_CW90, false, &fail_hooks, NULL, NULL, &err) == ALBUMEN_METADATA_NULL_POINTER);

    /* Non-UTF-8 path guards. */
    assert(albumen_metadata_read_file_json(bad_utf8, sizeof(bad_utf8), false, &json) == ALBUMEN_METADATA_INVALID_VALUE);
    assert(albumen_metadata_apply_edits(bad_utf8, sizeof(bad_utf8), ALBUMEN_IMAGE_FORMAT_JPEG, false, &edit, 1, NULL, 0, &fail_hooks, NULL, &err) == ALBUMEN_METADATA_INVALID_VALUE);
    albumen_metadata_free_string(err);
    err = NULL;
    assert(albumen_metadata_rotate_file(bad_utf8, sizeof(bad_utf8), ALBUMEN_IMAGE_FORMAT_JPEG, ALBUMEN_ROTATION_CW90, false, &fail_hooks, NULL, NULL, &err) == ALBUMEN_METADATA_INVALID_VALUE);
    albumen_metadata_free_string(err);
    err = NULL;

    /* Valid read + free_string(NULL) repeated safety (double-free on non-NULL is UB). */
    assert(albumen_metadata_read_file_json((const uint8_t *)argv[1], strlen(argv[1]),
                                           false, &json) == ALBUMEN_METADATA_OK);
    assert(json != NULL && strstr(json, "image_data_hash"));
    albumen_metadata_free_string(json);
    json = NULL;
    albumen_metadata_free_string(NULL);
    albumen_metadata_free_string(NULL);

    /* Failing replace hook leaves original intact and reports HookFailed. */
    assert(albumen_metadata_apply_edits((const uint8_t *)argv[1], strlen(argv[1]),
                                        ALBUMEN_IMAGE_FORMAT_PNG, false, &edit, 1,
                                        NULL, 0, &fail_hooks, NULL, &err) == ALBUMEN_METADATA_HOOK_FAILED);
    albumen_metadata_free_string(err);
    err = NULL;

    /* Optional argv[2]: truncated JPEG must fail edit without panicking. */
    if (argc >= 3) {
        int32_t rc = albumen_metadata_apply_edits((const uint8_t *)argv[2], strlen(argv[2]),
                                                  ALBUMEN_IMAGE_FORMAT_JPEG, false, &edit, 1,
                                                  NULL, 0, &fail_hooks, NULL, &err);
        assert(rc != ALBUMEN_METADATA_OK);
        albumen_metadata_free_string(err);
        err = NULL;
    }

    /* Optional argv[3]: read-only file in non-writable directory. */
    if (argc >= 4) {
        int32_t rc = albumen_metadata_apply_edits((const uint8_t *)argv[3], strlen(argv[3]),
                                                  ALBUMEN_IMAGE_FORMAT_PNG, false, &edit, 1,
                                                  NULL, 0, &fail_hooks, NULL, &err);
        assert(rc != ALBUMEN_METADATA_OK);
        albumen_metadata_free_string(err);
        err = NULL;
    }

    return 0;
}
