#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern int sqlite3_key(sqlite3 *, const void *, int);

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    char hex[80] = {0}, raw[80], consent[512] = {0};
    const char *key = getenv("MATCHWISE_DB_KEY");
    if (!key || !*key) {
        FILE *file = fopen(argv[2], "r");
        if (!file || fscanf(file, "%79s", hex) != 1) return 3;
        fclose(file);
        key = hex;
    }
    if (strlen(key) != 64 || strspn(key, "0123456789abcdefABCDEF") != 64) return 4;
    snprintf(raw, sizeof raw, "x'%.64s'", key);
    int verify = strcmp(argv[3], "verify") == 0;
    int read = verify || strcmp(argv[3], "read") == 0;
    sqlite3 *db = NULL;
    sqlite3_stmt *statement = NULL;
    const char *query = read
        ? "SELECT value FROM mm_meta WHERE org_id='default' AND key='ai_cloud_consent'"
        : "INSERT OR REPLACE INTO mm_meta(org_id,key,value) VALUES ('default','ai_cloud_consent',?)";
    if (verify) query = "SELECT count(*) FROM mm_profiles";
    int rc = sqlite3_open_v2(argv[1], &db, read ? SQLITE_OPEN_READONLY : SQLITE_OPEN_READWRITE, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_key(db, raw, (int)strlen(raw));
    if (rc == SQLITE_OK) rc = sqlite3_prepare_v2(db, query, -1, &statement, NULL);
    if (rc == SQLITE_OK && !read) {
        if (!fgets(consent, sizeof consent, stdin)) return 5;
        consent[strcspn(consent, "\r\n")] = 0;
        rc = sqlite3_bind_text(statement, 1, consent, -1, SQLITE_TRANSIENT);
    }
    if (rc == SQLITE_OK) rc = sqlite3_step(statement);
    if (read && rc == SQLITE_ROW) {
        if (verify && sqlite3_column_int64(statement, 0) != 0) return 6;
        if (!verify) puts((const char *)sqlite3_column_text(statement, 0));
        rc = SQLITE_DONE;
    }
    if (rc != SQLITE_DONE) fprintf(stderr, "Consent transfer failed: %s\n", sqlite3_errmsg(db));
    sqlite3_finalize(statement);
    sqlite3_close(db);
    return rc == SQLITE_DONE ? 0 : 1;
}
