// Run macOS libcurl initialization without Finch or a network request.
#include <curl/curl.h>

int main(void) {
    if (curl_global_init(CURL_GLOBAL_DEFAULT) != CURLE_OK)
        return 1;
    CURL *curl = curl_easy_init();
    int status = curl == NULL ? 2 : 0;
    if (curl != NULL)
        curl_easy_cleanup(curl);
    curl_global_cleanup();
    return status;
}
