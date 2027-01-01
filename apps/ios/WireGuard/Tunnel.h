// Keep in sync with the c-archive exports in main.go. NestState's caller frees
// the response.
int NestValidate(const char *profile, const char *host);
int NestState(const char *profile, const char *host, const char *pin,
              const char *token, const char *body, char **response);
void NestClose(void);
