import java.util.concurrent.Callable;

public class Payload implements Callable<String> {
    @Override
    public String call() {
        return "hidden-" + (6 * 7);
    }
}
