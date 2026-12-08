package dev.rewind.rt;

import java.util.Date;

/**
 * Deterministic java.util.Date subclass whose zero-arg constructor reads
 * Rewind's virtual clock instead of wall-clock System.currentTimeMillis().
 */
public class RewindDate extends Date {
    private static final long serialVersionUID = 1L;

    public RewindDate() {
        super(RewindHooks.currentTimeMillis());
    }

    public RewindDate(long date) {
        super(date);
    }

    @Deprecated
    public RewindDate(int year, int month, int date) {
        super(year, month, date);
    }

    @Deprecated
    public RewindDate(int year, int month, int date, int hrs, int min) {
        super(year, month, date, hrs, min);
    }

    @Deprecated
    public RewindDate(int year, int month, int date, int hrs, int min, int sec) {
        super(year, month, date, hrs, min, sec);
    }

    @Deprecated
    public RewindDate(String s) {
        super(s);
    }
}
