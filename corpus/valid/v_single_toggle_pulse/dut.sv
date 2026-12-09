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

    //@mut-begin site=latch_cap id=tog clk=clk_b q=tog_sync1 src=tog_a
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) tog_sync1 <= 1'b0;
        else          tog_sync1 <= tog_a; //@mut site=sync_s1 id=tog dst=tog_sync1 src=tog_a alt=alt_a sel=alt_a pulse_raw=raw_pulse_a
    end
    //@mut-end

    always_ff @(posedge clk_b or negedge rst_b_n) begin //@mut site=s2_edge id=tog clk=clk_b
        if (!rst_b_n) tog_sync2 <= 1'b0;
        else          tog_sync2 <= tog_sync1; //@mut site=sync_s2 id=tog dst=tog_sync2 s1=tog_sync1 src=tog_a mask=local_en en=alt_a
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            tog_dly <= 1'b0;
            dbg_q   <= 1'b0;
        end else begin
            tog_dly <= tog_sync2;
            dbg_q   <= local_en; //@mut site=s1_fanout id=tog dst=dbg_q s1=tog_sync1 local=local_en
        end
    end

    assign pulse_out = tog_sync2 ^ tog_dly;
endmodule
