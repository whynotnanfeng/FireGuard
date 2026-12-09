/*
 * ONNX Runtime 冒烟探针：验证镜像内置的 libonnxruntime 能加载模型并完成一次推理。
 *
 * 用途：CI 的 container job 中，ONNXRUNTIME_VERSION 变更必须被真实推理拦住，
 * 避免"镜像能构建、运行时加载失败"的版本漂移。
 *
 * 编译（在 bookworm 环境，避免 runner glibc 版本高于运行镜像）：
 *   gcc -O2 -I<onnxruntime>/include ort_probe.c -o ort_probe \
 *       -L<onnxruntime>/lib -lonnxruntime
 * 运行（探针与模型挂载进业务镜像）：
 *   LD_LIBRARY_PATH=/app/lib ./ort_probe tiny.onnx
 *
 * 退出码：0 = 通过；2 = 参数错误；3 = API 24 不可用；4 = 会话/推理/校验失败。
 */
#include <stdio.h>
#include <stdlib.h>

#include "onnxruntime_c_api.h"

#define INPUT_ELEMENTS (1 * 3 * 8 * 8)

int main(int argc, char** argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <model.onnx>\n", argv[0]);
        return 2;
    }

    const OrtApiBase* base = OrtGetApiBase();
    const OrtApi* api = base->GetApi(24);
    printf("ORT_VERSION=%s\n", base->GetVersionString());
    if (api == NULL) {
        fprintf(stderr, "OrtGetApi(24) 不可用\n");
        return 3;
    }
    printf("ORT_API24=available\n");

    OrtStatus* status = NULL;
    OrtEnv* env = NULL;
    OrtSessionOptions* options = NULL;
    OrtSession* session = NULL;
    OrtMemoryInfo* memory = NULL;
    OrtValue* input = NULL;
    OrtValue* output = NULL;
    OrtTensorTypeAndShapeInfo* shape = NULL;
    float* data = NULL;
    int rc = 4;

#define ORT_CHECK(call)                                                          \
    do {                                                                         \
        status = (call);                                                         \
        if (status != NULL) {                                                    \
            fprintf(stderr, "ORT 调用失败: %s\n", api->GetErrorMessage(status));  \
            api->ReleaseStatus(status);                                          \
            goto cleanup;                                                        \
        }                                                                        \
    } while (0)

    ORT_CHECK(api->CreateEnv(ORT_LOGGING_LEVEL_WARNING, "fg-ort-probe", &env));
    ORT_CHECK(api->CreateSessionOptions(&options));
    ORT_CHECK(api->SetIntraOpNumThreads(options, 1));
    ORT_CHECK(api->CreateSession(env, argv[1], options, &session));
    printf("SESSION_OK\n");

    data = (float*)malloc(sizeof(float) * INPUT_ELEMENTS);
    if (data == NULL) {
        fprintf(stderr, "内存分配失败\n");
        goto cleanup;
    }
    for (int i = 0; i < INPUT_ELEMENTS; i++) {
        data[i] = 1.0f;
    }

    ORT_CHECK(api->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &memory));
    const int64_t dims[4] = {1, 3, 8, 8};
    ORT_CHECK(api->CreateTensorWithDataAsOrtValue(memory, data, sizeof(float) * INPUT_ELEMENTS,
                                                  dims, 4, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
                                                  &input));

    const char* input_names[] = {"input"};
    const char* output_names[] = {"output"};
    ORT_CHECK(api->Run(session, NULL, input_names, (const OrtValue* const*)&input, 1,
                       output_names, 1, &output));

    ORT_CHECK(api->GetTensorTypeAndShape(output, &shape));
    size_t elements = 0;
    ORT_CHECK(api->GetTensorShapeElementCount(shape, &elements));
    float* values = NULL;
    ORT_CHECK(api->GetTensorMutableData(output, (void**)&values));
    printf("INFERENCE_OK elements=%zu\n", elements);

    if (elements != INPUT_ELEMENTS) {
        fprintf(stderr, "输出元素数不符: %zu != %d\n", elements, INPUT_ELEMENTS);
        goto cleanup;
    }
    for (size_t i = 0; i < elements; i++) {
        if (values[i] != 1.0f) {
            fprintf(stderr, "输出值不符: values[%zu]=%f\n", i, values[i]);
            goto cleanup;
        }
    }
    printf("OUTPUT_OK values=all-1.0\n");
    rc = 0;

cleanup:
    if (shape != NULL) api->ReleaseTensorTypeAndShapeInfo(shape);
    if (output != NULL) api->ReleaseValue(output);
    if (input != NULL) api->ReleaseValue(input);
    if (memory != NULL) api->ReleaseMemoryInfo(memory);
    if (session != NULL) api->ReleaseSession(session);
    if (options != NULL) api->ReleaseSessionOptions(options);
    if (env != NULL) api->ReleaseEnv(env);
    free(data);
    return rc;

#undef ORT_CHECK
}
