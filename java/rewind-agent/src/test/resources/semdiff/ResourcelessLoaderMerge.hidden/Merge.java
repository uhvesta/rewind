// Stack map frames of these methods need the common superclass of B and C (Base).
public class Merge {
    public static synchronized int go(boolean choose) {
        Base b = choose ? new B() : new C();
        return b.n();
    }

    public static int loop(int k) {
        Base b = null;
        int sum = 0;
        for (int i = 0; i < k; i++) {
            b = (i % 2 == 0) ? new B() : new C();
            synchronized (Merge.class) {
                Base inner = (i % 3 == 0) ? new C() : new B();
                sum += inner.n();
            }
        }
        return sum * 10 + (b == null ? -1 : b.n());
    }
}
