#ifndef ALBUMEN_METADATA_HPP
#define ALBUMEN_METADATA_HPP

// Header-only C++17 RAII wrapper over albumen_metadata.h (ADR 0009, Option A).

#include "albumen_metadata.h"

#include <array>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <optional>
#include <string_view>
#include <vector>

namespace albumen::metadata {

struct Hooks;

} // namespace albumen::metadata

// Global `extern "C" inline` trampolines give true C language linkage (required
// for function pointers passed to the Rust C ABI) while remaining ODR-safe across
// multiple C++17 translation units.
extern "C" inline std::int32_t albumen_metadata_cpp_before_replace(
    void* ctx,
    const std::uint8_t* target_utf8,
    std::size_t target_len
) noexcept;

extern "C" inline std::int32_t albumen_metadata_cpp_replace_atomic(
    void* ctx,
    const std::uint8_t* target_utf8,
    std::size_t target_len,
    const std::uint8_t* staged_utf8,
    std::size_t staged_len
) noexcept;

namespace albumen::metadata {

/// Move-only RAII guard for heap strings returned by the C ABI.
class OwnedString {
public:
    OwnedString() noexcept = default;
    explicit OwnedString(char* ptr) noexcept : ptr_(ptr) {}
    explicit OwnedString(AlbumenOwnedString raw) noexcept : ptr_(raw.ptr) {}

    ~OwnedString() noexcept {
        reset();
    }

    OwnedString(const OwnedString&) = delete;
    OwnedString& operator=(const OwnedString&) = delete;

    OwnedString(OwnedString&& other) noexcept : ptr_(other.ptr_) {
        other.ptr_ = nullptr;
    }

    OwnedString& operator=(OwnedString&& other) noexcept {
        if (this != &other) {
            reset();
            ptr_ = other.ptr_;
            other.ptr_ = nullptr;
        }
        return *this;
    }

    [[nodiscard]] bool empty() const noexcept {
        return ptr_ == nullptr || *ptr_ == '\0';
    }

    [[nodiscard]] const char* c_str() const noexcept {
        return ptr_ != nullptr ? ptr_ : "";
    }

    [[nodiscard]] std::string_view view() const noexcept {
        return ptr_ != nullptr ? std::string_view{ptr_} : std::string_view{};
    }

    void reset() noexcept {
        if (ptr_ != nullptr) {
            albumen_metadata_free_string(ptr_);
            ptr_ = nullptr;
        }
    }

private:
    char* ptr_ = nullptr;
};

/// C++17 view over a static catalog tag definition (zero-copy).
struct TagDef {
    std::string_view id;
    std::string_view ifd_path;
    std::string_view english_name;
    std::string_view zh_label;
    std::string_view en_label;
    std::uint32_t category = 0;
    bool is_common = false;
    std::uint32_t value_kind = 0;
    std::uint32_t editability = 0;
    std::uint8_t writable_formats_mask = 0;

    static TagDef from_raw(const AlbumenTagDef& raw) noexcept {
        return TagDef{
            std::string_view{raw.id, raw.id_len},
            std::string_view{raw.ifd_path, raw.ifd_path_len},
            std::string_view{raw.english_name, raw.english_name_len},
            std::string_view{raw.zh_label, raw.zh_label_len},
            std::string_view{raw.en_label, raw.en_label_len},
            raw.category,
            raw.is_common,
            raw.value_kind,
            raw.editability,
            raw.writable_formats_mask,
        };
    }
};

/// Result returned by [`validate`].
struct ValidationResult {
    AlbumenMetadataStatus status = ALBUMEN_METADATA_OK;
    OwnedString error{};

    [[nodiscard]] bool ok() const noexcept {
        return status == ALBUMEN_METADATA_OK;
    }
};

/// Result returned by [`parse_exposure_time`].
struct ExposureTimeResult {
    AlbumenMetadataStatus status = ALBUMEN_METADATA_OK;
    std::uint32_t num = 0;
    std::uint32_t den = 0;

    [[nodiscard]] bool ok() const noexcept {
        return status == ALBUMEN_METADATA_OK;
    }
};

/// Single tag edit passed to [`apply_edits`]. Leave `value` disengaged to remove a tag.
struct Edit {
    std::string_view tag_id{};
    std::optional<std::string_view> value{};
};

/// Exception-safe host callback adapter for atomic file replacement (ADR 0009).
struct Hooks {
    std::function<std::int32_t(std::string_view target_utf8)> before_replace{};
    std::function<std::int32_t(std::string_view target_utf8, std::string_view staged_utf8)>
        replace_atomic{};
};

/// Move-only result returned by [`read_file_json`].
struct JsonResult {
    AlbumenMetadataStatus status = ALBUMEN_METADATA_OK;
    OwnedString json{};

    [[nodiscard]] bool ok() const noexcept {
        return status == ALBUMEN_METADATA_OK;
    }
};

/// Move-only result returned by [`apply_edits`].
struct WriteResult {
    AlbumenMetadataStatus status = ALBUMEN_METADATA_OK;
    std::array<std::uint8_t, 32> digest{};
    OwnedString error{};

    [[nodiscard]] bool ok() const noexcept {
        return status == ALBUMEN_METADATA_OK;
    }
};

/// Move-only result returned by [`rotate_file`].
struct RotateResult {
    AlbumenMetadataStatus status = ALBUMEN_METADATA_OK;
    std::uint8_t new_orientation = 1;
    std::array<std::uint8_t, 32> digest{};
    OwnedString error{};

    [[nodiscard]] bool ok() const noexcept {
        return status == ALBUMEN_METADATA_OK;
    }
};

namespace detail {

inline AlbumenHooks make_raw_hooks(const Hooks& hooks) noexcept {
    return AlbumenHooks{
        const_cast<Hooks*>(&hooks),
        hooks.before_replace ? &albumen_metadata_cpp_before_replace : nullptr,
        hooks.replace_atomic ? &albumen_metadata_cpp_replace_atomic : nullptr,
    };
}

} // namespace detail

[[nodiscard]] inline std::uint32_t abi_version() noexcept {
    return albumen_metadata_abi_version();
}

[[nodiscard]] inline std::size_t tag_count() noexcept {
    return albumen_metadata_tag_count();
}

[[nodiscard]] inline bool supports_write(std::uint32_t format) noexcept {
    return albumen_metadata_supports_write(format);
}

[[nodiscard]] inline bool supports_write(AlbumenImageFormat format) noexcept {
    return albumen_metadata_supports_write(static_cast<std::uint32_t>(format));
}

[[nodiscard]] inline std::string_view format_status(std::int32_t status_code) noexcept {
    return std::string_view{albumen_metadata_format_status(status_code)};
}

[[nodiscard]] inline std::optional<TagDef> tag_get(std::size_t index) noexcept {
    AlbumenTagDef raw{};
    if (albumen_metadata_tag_get(index, &raw) != ALBUMEN_METADATA_OK) {
        return std::nullopt;
    }
    return TagDef::from_raw(raw);
}

[[nodiscard]] inline std::vector<TagDef> catalog() {
    const std::size_t count = tag_count();
    std::vector<TagDef> out;
    out.reserve(count);
    for (std::size_t i = 0; i < count; ++i) {
        if (auto def = tag_get(i)) {
            out.push_back(*def);
        }
    }
    return out;
}

[[nodiscard]] inline std::vector<std::size_t> search(
    std::string_view query,
    bool common_only = false
) {
    const auto* query_ptr =
        query.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(query.data());
    std::size_t total = 0;
    if (albumen_metadata_tag_search(query_ptr, query.size(), common_only, nullptr, 0, &total)
        != ALBUMEN_METADATA_OK) {
        return {};
    }
    if (total == 0) {
        return {};
    }
    std::vector<std::size_t> indices(total, 0);
    std::size_t total_after = 0;
    if (albumen_metadata_tag_search(
            query_ptr,
            query.size(),
            common_only,
            indices.data(),
            indices.size(),
            &total_after
        )
        != ALBUMEN_METADATA_OK) {
        return {};
    }
    if (total_after < indices.size()) {
        indices.resize(total_after);
    }
    return indices;
}

[[nodiscard]] inline ValidationResult validate(
    std::string_view tag_id,
    std::string_view value
) noexcept {
    char* err_ptr = nullptr;
    const auto* id_ptr =
        tag_id.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(tag_id.data());
    const auto* val_ptr =
        value.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(value.data());
    const std::int32_t rc = albumen_metadata_validate_value(
        id_ptr,
        tag_id.size(),
        val_ptr,
        value.size(),
        &err_ptr
    );
    return ValidationResult{
        static_cast<AlbumenMetadataStatus>(rc),
        OwnedString{err_ptr},
    };
}

[[nodiscard]] inline ExposureTimeResult parse_exposure_time(std::string_view text) noexcept {
    std::uint32_t num = 0;
    std::uint32_t den = 0;
    const auto* ptr =
        text.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(text.data());
    const std::int32_t rc =
        albumen_metadata_parse_exposure_time(ptr, text.size(), &num, &den);
    return ExposureTimeResult{
        static_cast<AlbumenMetadataStatus>(rc),
        num,
        den,
    };
}

[[nodiscard]] inline JsonResult read_file_json(
    std::string_view path_utf8,
    bool is_cloud_placeholder = false
) noexcept {
    char* json_ptr = nullptr;
    const auto* path_ptr =
        path_utf8.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(path_utf8.data());
    const std::int32_t rc = albumen_metadata_read_file_json(
        path_ptr,
        path_utf8.size(),
        is_cloud_placeholder,
        &json_ptr
    );
    return JsonResult{
        static_cast<AlbumenMetadataStatus>(rc),
        OwnedString{json_ptr},
    };
}

[[nodiscard]] inline WriteResult apply_edits(
    std::string_view path_utf8,
    AlbumenImageFormat format,
    const std::vector<Edit>& edits,
    const Hooks& hooks,
    std::optional<std::string_view> xmp_packet = std::nullopt,
    bool is_cloud_placeholder = false
) {
    std::vector<AlbumenEdit> raw_edits;
    raw_edits.reserve(edits.size());
    for (const auto& edit : edits) {
        const auto* id_ptr = edit.tag_id.empty()
            ? nullptr
            : reinterpret_cast<const std::uint8_t*>(edit.tag_id.data());
        const std::uint8_t* val_ptr = nullptr;
        std::size_t val_len = 0;
        if (edit.value.has_value()) {
            val_len = edit.value->size();
            val_ptr = edit.value->empty()
                ? reinterpret_cast<const std::uint8_t*>("")
                : reinterpret_cast<const std::uint8_t*>(edit.value->data());
        }
        raw_edits.push_back(AlbumenEdit{
            id_ptr,
            edit.tag_id.size(),
            val_ptr,
            val_len,
        });
    }

    const std::uint8_t* xmp_ptr = nullptr;
    std::size_t xmp_len = 0;
    if (xmp_packet.has_value()) {
        xmp_len = xmp_packet->size();
        xmp_ptr = xmp_packet->empty()
            ? reinterpret_cast<const std::uint8_t*>("")
            : reinterpret_cast<const std::uint8_t*>(xmp_packet->data());
    }

    const AlbumenHooks raw_hooks = detail::make_raw_hooks(hooks);
    const auto* path_ptr =
        path_utf8.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(path_utf8.data());
    std::array<std::uint8_t, 32> digest{};
    char* err_ptr = nullptr;
    const std::int32_t rc = albumen_metadata_apply_edits(
        path_ptr,
        path_utf8.size(),
        static_cast<std::uint32_t>(format),
        is_cloud_placeholder,
        raw_edits.empty() ? nullptr : raw_edits.data(),
        raw_edits.size(),
        xmp_ptr,
        xmp_len,
        &raw_hooks,
        digest.data(),
        &err_ptr
    );
    return WriteResult{
        static_cast<AlbumenMetadataStatus>(rc),
        digest,
        OwnedString{err_ptr},
    };
}

[[nodiscard]] inline RotateResult rotate_file(
    std::string_view path_utf8,
    AlbumenImageFormat format,
    AlbumenRotationStep step,
    const Hooks& hooks,
    bool is_cloud_placeholder = false
) noexcept {
    const AlbumenHooks raw_hooks = detail::make_raw_hooks(hooks);
    const auto* path_ptr =
        path_utf8.empty() ? nullptr : reinterpret_cast<const std::uint8_t*>(path_utf8.data());
    std::uint8_t new_orientation = 1;
    std::array<std::uint8_t, 32> digest{};
    char* err_ptr = nullptr;
    const std::int32_t rc = albumen_metadata_rotate_file(
        path_ptr,
        path_utf8.size(),
        static_cast<std::uint32_t>(format),
        static_cast<std::uint32_t>(step),
        is_cloud_placeholder,
        &raw_hooks,
        &new_orientation,
        digest.data(),
        &err_ptr
    );
    return RotateResult{
        static_cast<AlbumenMetadataStatus>(rc),
        new_orientation,
        digest,
        OwnedString{err_ptr},
    };
}

} // namespace albumen::metadata

extern "C" inline std::int32_t albumen_metadata_cpp_before_replace(
    void* ctx,
    const std::uint8_t* target_utf8,
    std::size_t target_len
) noexcept {
    if (ctx == nullptr || (target_len > 0 && target_utf8 == nullptr)) {
        return ALBUMEN_METADATA_NULL_POINTER;
    }
    try {
        const auto* hooks = static_cast<const albumen::metadata::Hooks*>(ctx);
        if (!hooks->before_replace) {
            return ALBUMEN_METADATA_NULL_POINTER;
        }
        const std::string_view target{
            target_len == 0 ? "" : reinterpret_cast<const char*>(target_utf8),
            target_len,
        };
        return hooks->before_replace(target);
    } catch (...) {
        return ALBUMEN_METADATA_HOOK_FAILED;
    }
}

extern "C" inline std::int32_t albumen_metadata_cpp_replace_atomic(
    void* ctx,
    const std::uint8_t* target_utf8,
    std::size_t target_len,
    const std::uint8_t* staged_utf8,
    std::size_t staged_len
) noexcept {
    if (ctx == nullptr
        || (target_len > 0 && target_utf8 == nullptr)
        || (staged_len > 0 && staged_utf8 == nullptr)) {
        return ALBUMEN_METADATA_NULL_POINTER;
    }
    try {
        const auto* hooks = static_cast<const albumen::metadata::Hooks*>(ctx);
        if (!hooks->replace_atomic) {
            return ALBUMEN_METADATA_NULL_POINTER;
        }
        const std::string_view target{
            target_len == 0 ? "" : reinterpret_cast<const char*>(target_utf8),
            target_len,
        };
        const std::string_view staged{
            staged_len == 0 ? "" : reinterpret_cast<const char*>(staged_utf8),
            staged_len,
        };
        return hooks->replace_atomic(target, staged);
    } catch (...) {
        return ALBUMEN_METADATA_HOOK_FAILED;
    }
}

#endif // ALBUMEN_METADATA_HPP
