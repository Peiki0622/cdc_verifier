module b_sem_fast_to_slow_pulse (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic pulse_in,
    output logic pulse_out
);
    logic pulse_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) pulse_a <= 1'b0;
        else        pulse_a <= pulse_in;
    end

    logic sync1, sync2, sync_d;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin sync1 <= 1'b0; sync2 <= 1'b0; sync_d <= 1'b0; end
        else        begin sync1 <= pulse_a; sync2 <= sync1; sync_d <= sync2; end
    end
    assign pulse_out = sync2 & ~sync_d;
endmodule
