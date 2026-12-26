#ifndef OTPNANO_H
#define OTPNANO_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

/* Finds the one-time code in a message. Strings are UTF-8 and NUL-terminated; any of them may be NULL.
   Writes the code to out (64 bytes is plenty) and its confidence (0..1) if that pointer is not NULL.
   Returns the code's length, 0 if there is no code, -1 on a bad argument or too small a buffer. Thread-safe. */
int32_t otpnano_extract(const char *title, const char *text, const char *html,
                        char *out, size_t out_len, float *confidence);

#ifdef __cplusplus
}
#endif
#endif
