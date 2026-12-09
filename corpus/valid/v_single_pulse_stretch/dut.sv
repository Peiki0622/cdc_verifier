module v_single_pulse_stretch (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic pulse_in,
    output logic pulse_out
);
    logic [1:0] cnt_a;
    logic       stretch_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            cnt_a     <= 2'd0;
            stretch_a <= 1'b0;
        end else if (pulse_in) begin
            cnt_a     <= 2'd3;
            stretch_a <= 1'b1;
        end else if (cnt_a != 2'd0) begin
            cnt_a     <= cnt_a - 2'd1;
            stretch_a <= 1'b1;
        end else begin
            stretch_a <= 1'b0;
        end
    end

    logic sync1, sync2, sync_d;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1  <= 1'b0;
            sync2  <= 1'b0;
            sync_d <= 1'b0;
        end else begin
            sync1  <= stretch_a;
            sync2  <= sync1;
            sync_d <= sync2;
        end
    end
    assign pulse_out = sync2 & ~sync_d;
endmodule
