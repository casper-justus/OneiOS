/*
 * Host test of hosted 0125 (kernel/tests/host.sh builds it): oneios_jobs_list_add, taken from
 * 0125-disable-jobs-add.patch's own lines into add.c. Checks: labels appended after a comma; "-" and an empty list take
 * the added labels alone; empty names skipped; a label that would not fit whole is left out with the rest (the list
 * stays a list of whole labels, NUL-terminated); the count of labels added; and 0134's 2048-byte
 * final buffer carrying the Galaxy A17's complete 39-label list where the old 1024-byte buffer
 * omitted its last label.
 */
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include "add.c"

static int failures;
#define CHECK(cond) do { if (!(cond)) { printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); failures++; } } while (0)

/* 0093/0094's default list, followed by the Galaxy A17's requested additions (0125). */
static const char disable_default[] =
	"com.apple.accessibility.axassetsd,com.apple.aonsensed,com.apple.prngseedd,"
	"com.apple.osanalytics.osanalyticshelper,com.apple.osanalytics.osanalyticshelper.agent,"
	"com.apple.analyticsagent,com.apple.audioanalyticsd,com.apple.cloudtelemetryd,"
	"com.apple.diagnosticextensionsd,com.apple.diagnosticspushd,com.apple.ecosystemanalyticsd,"
	"com.apple.geoanalyticsd,com.apple.hangtelemetryd,com.apple.inputanalyticsd,"
	"com.apple.libsqlite3.dbtelemetryd,com.apple.perfpowermetricd,com.apple.rtcreportingd,"
	"com.apple.symptomsd-diag,com.apple.usbctelemetryd,com.apple.wifianalyticsd,"
	"com.apple.wirelessinsightsd";
static const char a17_add[] =
	"com.apple.WorkflowKit.BackgroundShortcutRunner,com.apple.momentsd,com.apple.coreduetd,"
	"com.apple.modelcatalogd,com.apple.mediastream.mstreamd,com.apple.mediaanalysisd,"
	"com.apple.mediaanalysisd.service,com.apple.locationd,com.apple.searchpartyd,com.apple.parsecd,"
	"com.apple.spotlightknowledged,com.apple.spotlightknowledged.updater,com.apple.homed,"
	"com.apple.financed,com.apple.PerfPowerServices,com.apple.biomed,com.apple.analyticsd,"
	"com.apple.tipsd";

int
main(void)
{
	char l[64];

	strcpy(l, "com.apple.a,com.apple.b");
	CHECK(oneios_jobs_list_add(l, sizeof(l), "com.apple.c,com.apple.d") == 2);
	CHECK(strcmp(l, "com.apple.a,com.apple.b,com.apple.c,com.apple.d") == 0);

	strcpy(l, "-");
	CHECK(oneios_jobs_list_add(l, sizeof(l), "x.y") == 1 && strcmp(l, "x.y") == 0);

	l[0] = '\0';
	CHECK(oneios_jobs_list_add(l, sizeof(l), ",,x.y,,z.w,") == 2 && strcmp(l, "x.y,z.w") == 0);

	strcpy(l, "a");
	CHECK(oneios_jobs_list_add(l, sizeof(l), "") == 0 && strcmp(l, "a") == 0);

	char small[12];
	strcpy(small, "aaaa");                       /* 4 used; ",bbbbbb" makes 11 + NUL = 12: fits */
	CHECK(oneios_jobs_list_add(small, sizeof(small), "bbbbbb,cc") == 1);
	CHECK(strcmp(small, "aaaa,bbbbbb") == 0);    /* ",cc" would make 14: left out */
	strcpy(small, "aaaa");
	CHECK(oneios_jobs_list_add(small, sizeof(small), "bbbbbbb") == 0 && strcmp(small, "aaaa") == 0);

	/* The A17's old 1024-byte final buffer omitted the last requested label. */
	char old_a17[1024];
	strcpy(old_a17, disable_default);
	CHECK(oneios_jobs_list_add(old_a17, sizeof(old_a17), a17_add) == 17);
	CHECK(strstr(old_a17, "com.apple.tipsd") == NULL);

	/* 0134's 2048-byte final buffer carries the complete 39-label list. */
	char a17[2048];
	strcpy(a17, disable_default);
	CHECK(oneios_jobs_list_add(a17, sizeof(a17), a17_add) == 18);
	CHECK(strstr(a17, ",com.apple.tipsd") != NULL);
	CHECK(strlen(a17) == 1033);

	if (failures == 0) {
		printf("0125/0134: oneios_jobs_list_add: 10 cases\n");
	}
	return failures != 0;
}
