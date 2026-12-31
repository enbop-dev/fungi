package org.example.fungidnssmoke;

import android.app.Activity;
import android.app.Instrumentation;
import android.content.Context;
import android.os.Bundle;
import java.io.File;
import java.util.concurrent.TimeUnit;

// Exercise nativeLibraryDir and child processes under an app UID. No Flutter engine.
public final class Smoke extends Instrumentation {
    @Override public void onCreate(Bundle args) {
        super.onCreate(args);
        start();
    }

    @Override public void onStart() {
        Bundle report = new Bundle();
        Process proc = null;
        try {
            Context app = getTargetContext();
            File dir = new File(app.getApplicationInfo().nativeLibraryDir);
            File work = app.getFilesDir();
            File cli = new File(dir, "libfungi.so");
            if (android.os.Process.myUid() < 10000 || !cli.canExecute())
                throw new IllegalStateException("missing app sandbox or executable");
            proc = new ProcessBuilder(cli.getPath(), "-f", work.getPath(), "info", "build", "--json")
                .directory(work).redirectErrorStream(true).redirectOutput(new File(work, "build.json"))
                .start();
            if (!proc.waitFor(15, TimeUnit.SECONDS) || proc.exitValue() != 0)
                throw new IllegalStateException("native CLI could not start");
            ProcessBuilder pb = new ProcessBuilder(
                new File(dir, "libsmoke.so").getPath(),
                cli.getPath(), work.getPath(), "app");
            pb.directory(work);
            pb.environment().put("HOME", work.getPath());
            pb.environment().put("TMPDIR", app.getCacheDir().getPath());
            File log = new File(work, "smoke.log");
            proc = pb.redirectErrorStream(true).redirectOutput(log).start();
            if (!proc.waitFor(260, TimeUnit.SECONDS) || proc.exitValue() != 0)
                throw new IllegalStateException("native app smoke failed");
            boolean marker = false;
            int circuits = 0;
            StringBuilder evidence = new StringBuilder();
            try (java.io.BufferedReader reader = new java.io.BufferedReader(new java.io.FileReader(log))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    if (line.equals("FUNGI_DNS_SMOKE_OK")) marker = true;
                    if (line.startsWith("PASS ") && line.endsWith("authenticated circuit and ping"))
                        circuits++;
                    if (line.startsWith("PASS ") || line.startsWith("SKIP DNS6 "))
                        evidence.append(line).append("\n");
                }
            }
            if (!marker || circuits < 5) throw new IllegalStateException("incomplete subprocess run");
            report.putString("stream", evidence.toString());
            report.putString("result", "FUNGI_DNS_APP_OK");
            finish(Activity.RESULT_OK, report);
        } catch (Exception failure) {
            if (proc != null) proc.destroy();
            report.putString("failure", failure.toString());
            finish(Activity.RESULT_CANCELED, report);
        }
    }
}
