#include "albumen_metadata.hpp"
#include <cassert>
#include <cstdio>
#include <string>
#ifdef _WIN32
#include <filesystem>
#endif

int main(int argc, char **argv) {
    using namespace albumen::metadata;
    assert(argc == 2 && abi_version() == ALBUMEN_METADATA_ABI_VERSION);
    assert(catalog().size() == tag_count());
    assert(!validate("IFD0:Orientation", "9").ok());
    Hooks hooks;
    hooks.before_replace = [](auto) { return 0; };
    hooks.replace_atomic = [](auto target, auto staged) {
#ifdef _WIN32
        // CRT rename fails if the target exists. Use the C++17 replacement semantics.
        std::error_code error;
        std::filesystem::rename(std::filesystem::u8path(staged), std::filesystem::u8path(target), error);
        return error ? -1 : 0;
#else
        return std::rename(std::string(staged).c_str(), std::string(target).c_str());
#endif
    };
    const auto result = apply_edits(argv[1], ALBUMEN_IMAGE_FORMAT_PNG,
                                    {{"IFD0:Artist", "AbiSample"}}, hooks);
    assert(result.ok());
    auto json = read_file_json(argv[1]);
    assert(json.ok() && json.json.view().find("AbiSample") != std::string_view::npos);
    assert(!read_file_json(argv[1], true).ok());
}
