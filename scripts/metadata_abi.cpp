#include "albumen_metadata.hpp"
#include <cassert>
#include <cstdio>
#include <string>
#ifdef _WIN32
#include <filesystem>
#endif

int main(int argc, char **argv) {
    using namespace albumen::metadata;
    assert(argc >= 2 && abi_version() == ALBUMEN_METADATA_ABI_VERSION);
    assert(catalog().size() == tag_count());
    assert(!validate("IFD0:Orientation", "9").ok());

    // Null / empty path and missing hook guards.
    assert(read_file_json("").status == ALBUMEN_METADATA_NULL_POINTER);
    const std::string_view bad_utf8("\xFF\xFE\x80", 3);
    assert(read_file_json(bad_utf8).status == ALBUMEN_METADATA_INVALID_VALUE);
    Hooks empty_hooks{};
    assert(apply_edits(argv[1], ALBUMEN_IMAGE_FORMAT_PNG, {{"IFD0:Artist", "X"}}, empty_hooks).status ==
           ALBUMEN_METADATA_NULL_POINTER);
    assert(apply_edits(bad_utf8, ALBUMEN_IMAGE_FORMAT_JPEG, {{"IFD0:Artist", "X"}}, empty_hooks).status ==
           ALBUMEN_METADATA_NULL_POINTER);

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
    assert(apply_edits(bad_utf8, ALBUMEN_IMAGE_FORMAT_JPEG, {{"IFD0:Artist", "X"}}, hooks).status ==
           ALBUMEN_METADATA_INVALID_VALUE);

    const auto result = apply_edits(argv[1], ALBUMEN_IMAGE_FORMAT_PNG,
                                    {{"IFD0:Artist", "AbiSample"}}, hooks);
    assert(result.ok());
    auto json = read_file_json(argv[1]);
    assert(json.ok() && json.json.view().find("AbiSample") != std::string_view::npos);
    assert(!read_file_json(argv[1], true).ok());

    // Move-only OwnedString contract prevents double-free across moves and repeated reset().
    OwnedString moved = std::move(json.json);
    assert(json.json.empty());
    assert(!moved.empty());
    moved.reset();
    moved.reset();
    assert(moved.empty());

    if (argc >= 3) {
        const auto truncated = apply_edits(argv[2], ALBUMEN_IMAGE_FORMAT_JPEG,
                                           {{"IFD0:Artist", "Broken"}}, hooks);
        assert(!truncated.ok());
    }
    if (argc >= 4) {
        const auto readonly = apply_edits(argv[3], ALBUMEN_IMAGE_FORMAT_PNG,
                                          {{"IFD0:Artist", "Locked"}}, hooks);
        assert(!readonly.ok());
    }
}
