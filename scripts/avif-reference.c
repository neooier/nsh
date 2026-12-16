// Independent RGBA8 reference generator for the AVIF tests in nsh-core.
// Compile against libavif with its scalar converter (docs/dev/images.md).
#include <avif/avif.h>
#include <stdio.h>

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    avifDecoder *decoder = avifDecoderCreate();
    if (!decoder) return 1;
    avifResult result = avifDecoderSetIOFile(decoder, argv[1]);
    if (result == AVIF_RESULT_OK) result = avifDecoderParse(decoder);
    if (result != AVIF_RESULT_OK) {
        fprintf(stderr, "%s\n", avifResultToString(result));
        avifDecoderDestroy(decoder);
        return 1;
    }
    FILE *out = fopen(argv[2], "wb");
    if (!out) {
        avifDecoderDestroy(decoder);
        return 1;
    }
    int failed = 0;
    for (int i = 0; i < decoder->imageCount && !failed; ++i) {
        result = avifDecoderNextImage(decoder);
        if (result != AVIF_RESULT_OK) break;
        avifRGBImage rgb;
        avifRGBImageSetDefaults(&rgb, decoder->image);
        rgb.format = AVIF_RGB_FORMAT_RGBA;
        rgb.depth = 8;
        result = avifRGBImageAllocatePixels(&rgb);
        if (result != AVIF_RESULT_OK) break;
        result = avifImageYUVToRGB(decoder->image, &rgb);
        if (result == AVIF_RESULT_OK) {
            for (uint32_t y = 0; y < rgb.height; ++y) {
                if (fwrite(rgb.pixels + (size_t)y * rgb.rowBytes, 4, rgb.width, out) != rgb.width) {
                    failed = 1;
                    break;
                }
            }
        }
        avifRGBImageFreePixels(&rgb);
        if (result != AVIF_RESULT_OK) break;
    }
    if (result != AVIF_RESULT_OK) fprintf(stderr, "%s\n", avifResultToString(result));
    avifDecoderDestroy(decoder);
    return fclose(out) || failed || result != AVIF_RESULT_OK;
}
