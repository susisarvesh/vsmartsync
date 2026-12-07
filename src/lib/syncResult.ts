export type SyncNotice = {
  title: string;
  description: string;
  variant: "default" | "destructive" | "success";
};

export type SyncResultCounts = {
  synced: number;
  queued: number;
  failedCode: string | null;
};

export function syncResultNotices(
  result: SyncResultCounts,
  deviceName: string,
  failureMessage: (code: string) => string,
): SyncNotice[] {
  const notices: SyncNotice[] = [];
  if (result.synced > 0) {
    notices.push({
      title: "Users on the device",
      description: `${result.synced} confirmed on ${deviceName}.`,
      variant: "success",
    });
  }
  if (result.queued > 0) {
    notices.push({
      title: "Users queued for the device",
      description: `${result.queued} queued for ${deviceName}. They are not on the device yet.`,
      variant: "default",
    });
  }
  if (result.failedCode) {
    notices.push({
      title: "Some users were not added on the device",
      description: failureMessage(result.failedCode),
      variant: "destructive",
    });
  }
  return notices;
}
