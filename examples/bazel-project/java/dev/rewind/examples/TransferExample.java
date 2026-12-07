package dev.rewind.examples;

import java.util.concurrent.locks.ReentrantLock;

public class TransferExample {
    private static final class Account {
        final int id;
        final ReentrantLock lock = new ReentrantLock();
        int balance;

        Account(int id, int balance) {
            this.id = id;
            this.balance = balance;
        }
    }

    public void transferBuggy() throws InterruptedException {
        Account a = new Account(1, 100);
        Account b = new Account(2, 100);

        Thread t1 = new Thread(() -> transferUnsorted(a, b, 10));
        Thread t2 = new Thread(() -> transferUnsorted(b, a, 20));
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        if (a.balance + b.balance != 200) {
            throw new AssertionError("Total balance invariant broken");
        }
    }

    public void transferFixed() throws InterruptedException {
        Account a = new Account(1, 100);
        Account b = new Account(2, 100);

        Thread t1 = new Thread(() -> transferOrdered(a, b, 10));
        Thread t2 = new Thread(() -> transferOrdered(b, a, 20));
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        if (a.balance + b.balance != 200 || a.balance != 110 || b.balance != 90) {
            throw new AssertionError("Unexpected balances: a=" + a.balance + ", b=" + b.balance);
        }
    }

    private static void transferUnsorted(Account from, Account to, int amount) {
        from.lock.lock();
        try {
            to.lock.lock();
            try {
                from.balance -= amount;
                to.balance += amount;
            } finally {
                to.lock.unlock();
            }
        } finally {
            from.lock.unlock();
        }
    }

    private static void transferOrdered(Account from, Account to, int amount) {
        Account first = from.id < to.id ? from : to;
        Account second = from.id < to.id ? to : from;
        first.lock.lock();
        try {
            second.lock.lock();
            try {
                from.balance -= amount;
                to.balance += amount;
            } finally {
                second.lock.unlock();
            }
        } finally {
            first.lock.unlock();
        }
    }

    public static void main(String[] args) throws InterruptedException {
        new TransferExample().transferFixed();
    }
}
