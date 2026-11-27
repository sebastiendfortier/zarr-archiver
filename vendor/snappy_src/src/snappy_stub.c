#include "snappy-c.h"

snappy_status snappy_compress(const char* input, size_t input_length, char* compressed, size_t* compressed_length) {
    (void)input; (void)input_length; (void)compressed; (void)compressed_length;
    return SNAPPY_INVALID_INPUT;
}

snappy_status snappy_uncompress(const char* compressed, size_t compressed_length, char* uncompressed, size_t* uncompressed_length) {
    (void)compressed; (void)compressed_length; (void)uncompressed; (void)uncompressed_length;
    return SNAPPY_INVALID_INPUT;
}

size_t snappy_max_compressed_length(size_t source_length) {
    return 32 + source_length + source_length / 6;
}

snappy_status snappy_uncompressed_length(const char* compressed, size_t compressed_length, size_t* result) {
    (void)compressed; (void)compressed_length; (void)result;
    return SNAPPY_INVALID_INPUT;
}

snappy_status snappy_validate_compressed_buffer(const char* compressed, size_t compressed_length) {
    (void)compressed; (void)compressed_length;
    return SNAPPY_INVALID_INPUT;
}
