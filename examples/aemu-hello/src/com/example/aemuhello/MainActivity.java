package com.example.aemuhello;
import android.app.Activity;
import android.os.Bundle;
import android.view.View;
import android.widget.*;
public class MainActivity extends Activity {
  private int taps = 0;
  @Override protected void onCreate(Bundle b) {
    super.onCreate(b);
    LinearLayout root = new LinearLayout(this);
    root.setOrientation(LinearLayout.VERTICAL);
    TextView hello = new TextView(this);
    hello.setText("Hello AEMU Agent");
    hello.setTextSize(28);
    EditText input = new EditText(this);
    input.setHint("Type here");
    Button button = new Button(this);
    TextView count = new TextView(this);
    count.setText("taps=0");
    button.setText("Tap Me");
    button.setOnClickListener(new View.OnClickListener() {
      public void onClick(View v) { taps++; count.setText("taps=" + taps); }
    });
    root.addView(hello); root.addView(input); root.addView(button); root.addView(count);
    setContentView(root);
  }
}
