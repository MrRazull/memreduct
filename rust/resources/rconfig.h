// Mem Reduct — build-time-only stub of routine/src/rconfig.h for resource.rc.
//
// The Rust resource script needs only APP_COMMENT. This header is read by
// rc.exe while embedding resources; it adds no C/routine code and no runtime
// dependency. The value is copied verbatim from routine/src/rconfig.h.

#pragma once

#define APP_COMMENT \
	"What a tragedy it is for these words to fall upon deaf ears doomed to never reach their subject..."
