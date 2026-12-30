#include "albumen_metadata.h"
#include <assert.h>
#include <string.h>

int main(int argc, char **argv) {
    AlbumenTagDef tag;
    size_t count = 0;
    char *json = NULL;
    assert(argc == 2);
    assert(albumen_metadata_abi_version() == ALBUMEN_METADATA_ABI_VERSION);
    assert(albumen_metadata_tag_search(NULL, 0, false, NULL, 0, &count) == ALBUMEN_METADATA_OK);
    assert(count == albumen_metadata_tag_count() && count > 0);
    assert(albumen_metadata_tag_get(0, &tag) == ALBUMEN_METADATA_OK && tag.id_len > 0);
    assert(albumen_metadata_tag_get(count, &tag) == ALBUMEN_METADATA_OUT_OF_RANGE);
    assert(albumen_metadata_read_file_json((const uint8_t *)argv[1], strlen(argv[1]),
                                           false, &json) == ALBUMEN_METADATA_OK);
    assert(json != NULL && strstr(json, "image_data_hash"));
    albumen_metadata_free_string(json);
    return 0;
}
