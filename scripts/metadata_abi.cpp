#include "albumen_metadata.hpp"
#include <cassert>
#include <cstdio>
#include <string>

int main(int argc, char **argv) {
    using namespace albumen::metadata;
    assert(argc == 2 && abi_version() == ALBUMEN_METADATA_ABI_VERSION);
    assert(catalog().size() == tag_count());
    assert(!validate("IFD0:Orientation", "9").ok());
    Hooks hooks;
    hooks.before_replace = [](auto) { return 0; };
    hooks.replace_atomic = [](auto target, auto staged) {
        return std::rename(std::string(staged).c_str(), std::string(target).c_str());
    };
    const auto result = apply_edits(argv[1], ALBUMEN_IMAGE_FORMAT_PNG,
                                    {{"IFD0:Artist", "AbiSample"}}, hooks);
    assert(result.ok());
    auto json = read_file_json(argv[1]);
    assert(json.ok() && json.json.view().find("AbiSample") != std::string_view::npos);
    assert(!read_file_json(argv[1], true).ok());
}
