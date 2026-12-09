/* Prints the MSVC x64 sizes/offsets of the CUDA/NVDEC structs the Rust bindings declare.
   Build: cl /nologo /I ..\..\screen-mirror\third_party\nvcodec layout_check.c */
#include <stdio.h>
#include <stddef.h>
#include "dynlink_cuda.h"
#include "dynlink_nvcuvid.h"
#define S(t) printf("size %s %zu\n", #t, sizeof(t))
#define O(t, f) printf("off %s.%s %zu\n", #t, #f, offsetof(t, f))
int main(void) {
    S(CUDA_MEMCPY2D); O(CUDA_MEMCPY2D, dstArray);
    S(CUDA_EXTERNAL_MEMORY_HANDLE_DESC); O(CUDA_EXTERNAL_MEMORY_HANDLE_DESC, size);
    S(CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC);
    S(CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS);
    S(CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC);
    S(CUVIDDECODECAPS);
    S(CUVIDDECODECREATEINFO); O(CUVIDDECODECREATEINFO, vidLock);
    S(CUVIDRECONFIGUREDECODERINFO);
    S(CUVIDEOFORMAT); O(CUVIDEOFORMAT, video_signal_description);
    S(CUVIDSOURCEDATAPACKET);
    S(CUVIDPARSERPARAMS); O(CUVIDPARSERPARAMS, pUserData);
    S(CUVIDPROCPARAMS); O(CUVIDPROCPARAMS, output_stream);
    S(CUVIDGETDECODESTATUS);
    O(CUVIDPICPARAMS, CurrPicIdx); O(CUVIDPICPARAMS, intra_pic_flag);
    return 0;
}
