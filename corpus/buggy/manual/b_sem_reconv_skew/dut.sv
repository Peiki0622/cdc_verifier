module b_sem_reconv_skew (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic glitch_out
);
    logic a_q, b_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin a_q <= 1'b0; b_q <= 1'b1; end
        else        begin a_q <= d_in; b_q <= ~d_in; end
    end

    logic a_s1, a_s2, b_s1, b_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            a_s1 <= 1'b0; a_s2 <= 1'b0;
            b_s1 <= 1'b1; b_s2 <= 1'b1;
        end else begin
            a_s1 <= a_q;  a_s2 <= a_s1;
            b_s1 <= b_q;  b_s2 <= b_s1;
        end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) glitch_out <= 1'b0;
        else        glitch_out <= a_s2 & b_s2;
    end
endmodule
