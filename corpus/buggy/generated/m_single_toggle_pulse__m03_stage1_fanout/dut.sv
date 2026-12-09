module v_single_toggle_pulse (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_a_n,
    input  logic rst_b_n,
    input  logic pulse_in,
    input  logic alt_in,
    input  logic local_en,
    output logic pulse_out,
    output logic dbg_q
);
    logic tog_a, alt_a, raw_pulse_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            tog_a       <= 1'b0;
            alt_a       <= 1'b0;
            raw_pulse_a <= 1'b0;
        end else begin
            if (pulse_in) tog_a <= ~tog_a;
            alt_a       <= alt_in;
            raw_pulse_a <= pulse_in;
        end
    end

    logic tog_sync1, tog_sync2, tog_dly;

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) tog_sync1 <= 1'b0;
        else          tog_sync1 <= tog_a;
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) tog_sync2 <= 1'b0;
        else          tog_sync2 <= tog_sync1;
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            tog_dly <= 1'b0;
            dbg_q   <= 1'b0;
        end else begin
            tog_dly <= tog_sync2;
            dbg_q   <= tog_sync1 & local_en;
        end
    end

    assign pulse_out = tog_sync2 ^ tog_dly;
endmodule
